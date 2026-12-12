//! Paced Discord writes: every attempt reserves a globally spaced slot, with
//! the retry classes the upstream OrionQuests traffic queue uses.

use std::cell::Cell;

use crate::sunbird::plugin::{
   discord::Response,
   discord_write::{
      Write,
      WriteMethod,
      send,
   },
   host::{
      current_user,
      now,
      sleep,
   },
   json::Value,
};

/// Upstream paces every request, success or failure, by 1200 to 1800 ms.
const PACE_MS: u64 = 1_200;
const PACE_JITTER_MS: u64 = 600;
/// Every retry carries an extra 200 to 800 ms.
const RETRY_MS: u64 = 200;
const RETRY_JITTER_MS: u64 = 600;
/// A global 429 also waits 250 to 750 ms, since this port has no queue to wake.
const GLOBAL_MS: u64 = 250;
const GLOBAL_JITTER_MS: u64 = 500;
/// No retry goes out sooner than this, even when Discord asks for less.
const MIN_RETRY_MS: u64 = 250;
/// Discord's cooldowns are short, but a body can claim any length.
const MAX_RETRY_MS: u64 = 86_400_000;
/// The host caps one `sleep` call at an hour.
const MAX_SLEEP_MS: u64 = 3_600_000;
/// Total attempts are this plus the first one.
const MAX_RETRIES: u32 = 3;

thread_local! {
   /// The earliest epoch millisecond the next request may start. A caller
   /// reserves a slot before sleeping, so concurrent quests stay spaced
   /// instead of waking together and bursting.
   static NEXT: Cell<u64> = const { Cell::new(0) };
   /// A global 429 blocks every lane, not only the job that received it.
   static BLOCKED_UNTIL: Cell<u64> = const { Cell::new(0) };
}

/// The run and account a request belongs to. A write is dropped when the
/// engine stopped or the foreground account changed while it waited.
#[derive(Clone, Copy)]
pub struct Guard {
   run:     u64,
   account: Option<u64>,
}

impl Guard {
   /// A write for the current run, with no account binding.
   pub fn run(run: u64) -> Self {
      Self { run, account: None }
   }

   /// A write that must only go out while `account` is in front.
   pub fn account(run: u64, account: u64) -> Self {
      Self {
         run,
         account: Some(account),
      }
   }

   pub(crate) fn check(self) -> Result<(), String> {
      if self.run != crate::generation() {
         return Err("the engine stopped during this task".to_owned());
      }
      if let Some(account) = self.account
         && current_user() != Some(account)
      {
         return Err("the Discord account changed during this task".to_owned());
      }
      Ok(())
   }
}

/// `base` plus 0 to `span` milliseconds, derived from the clock so pacing never
/// needs a random source.
fn wobble(base: u64, span: u64, divisor: u64) -> u64 {
   base + now() / divisor % (span + 1)
}

fn retryable(status: u16) -> bool {
   matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

/// Upstream's `2^attempt` seconds: 1 s, 2 s, then 4 s.
fn backoff(attempt: u32) -> u64 {
   2u64.pow(attempt) * 1_000
}

#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   reason = "finite, non-negative, and clamped to MAX_RETRY_MS"
)]
fn retry_after_ms(seconds: f64) -> Option<u64> {
   if !seconds.is_finite() || seconds < 0.0 {
      return None;
   }
   Some((seconds * 1_000.0).ceil().min(MAX_RETRY_MS as f64) as u64)
}

/// A 429 body carrying `"global": true`, which pauses every lane.
fn global_429(response: &Response) -> bool {
   response.status == 429
      && Value::parse(&response.body)
         .and_then(|body| body.get("global"))
         .and_then(|value| value.boolean())
         == Some(true)
}

/// The wait before a retried status, preferring Discord's own `retry_after`.
/// The body is untrusted, so anything unreadable falls back to the backoff.
fn retry_delay(response: &Response, attempt: u32) -> u64 {
   let body = Value::parse(&response.body);
   let retry_after = body
      .as_ref()
      .and_then(|body| body.get("retry_after"))
      .and_then(|value| value.number())
      .and_then(retry_after_ms);
   let mut delay =
      retry_after.unwrap_or_else(|| backoff(attempt)) + wobble(RETRY_MS, RETRY_JITTER_MS, 13);
   if global_429(response) {
      delay += wobble(GLOBAL_MS, GLOBAL_JITTER_MS, 17);
   }
   delay.clamp(MIN_RETRY_MS, MAX_RETRY_MS)
}

/// The wait after a transport failure, which carries no body to read.
fn transport_delay(attempt: u32) -> u64 {
   backoff(attempt) + wobble(RETRY_MS, RETRY_JITTER_MS, 13)
}

/// Host `sleep` takes at most an hour per call, so long waits are chunked.
async fn wait(mut ms: u64) {
   while ms > 0 {
      let step = ms.min(MAX_SLEEP_MS);
      sleep(step as u32).await;
      ms -= step;
   }
}

/// Waits for this caller's reserved slot and reserves the next one, so
/// concurrent tasks are spaced instead of waking together and bursting. A
/// global cooldown is rechecked after the slot wait, because another job may
/// have received a 429 while this one slept.
async fn pace() {
   loop {
      let blocked = BLOCKED_UNTIL.get().saturating_sub(now());
      if blocked > 0 {
         wait(blocked).await;
         continue;
      }
      let scheduled = NEXT.get().max(now());
      NEXT.set(scheduled + wobble(PACE_MS, PACE_JITTER_MS, 7));
      let delay = scheduled.saturating_sub(now());
      if delay > 0 {
         wait(delay).await;
      }
      if BLOCKED_UNTIL.get() <= now() {
         return;
      }
   }
}

/// Writes `path` with `body`, pacing and retrying. `Err` is a transport-level
/// failure, a stop, or an account change; HTTP statuses come back in the
/// `Response`.
pub async fn send_json(
   method: WriteMethod,
   path: &str,
   body: Option<String>,
   guard: Guard,
) -> Result<Response, String> {
   let mut attempt = 0;
   loop {
      guard.check()?;
      pace().await;
      guard.check()?;
      let request = Write {
         method,
         path: path.to_owned(),
         body: body.clone(),
      };
      match send(request).await {
         Ok(response) => {
            guard.check()?;
            if retryable(response.status) && attempt < MAX_RETRIES {
               let delay = retry_delay(&response, attempt);
               if global_429(&response) {
                  BLOCKED_UNTIL.set(BLOCKED_UNTIL.get().max(now().saturating_add(delay)));
               }
               crate::log_info(&format!(
                  "{path} returned HTTP {}, retrying in {}s",
                  response.status,
                  delay.div_ceil(1_000)
               ));
               wait(delay).await;
            } else {
               break Ok(response);
            }
         },
         Err(err) => {
            guard.check()?;
            if attempt >= MAX_RETRIES {
               break Err(err.name().to_owned());
            }
            wait(transport_delay(attempt)).await;
         },
      }
      attempt += 1;
   }
}

/// One try with the same pacing, for a caller that schedules its own retries.
/// Enrollment uses this so a 429 returns to the scan instead of sleeping out
/// Discord's `retry_after` and stalling every other quest.
pub async fn send_once(
   method: WriteMethod,
   path: &str,
   body: Option<String>,
   guard: Guard,
) -> Result<Response, String> {
   guard.check()?;
   pace().await;
   guard.check()?;
   let response = send(Write {
      method,
      path: path.to_owned(),
      body,
   })
   .await
   .map_err(|err| err.name().to_owned())?;
   guard.check()?;
   // A global limit answers for every lane, so record it even though this
   // caller only gets one try.
   if response.status == 429 {
      let delay = retry_delay(&response, 0);
      if global_429(&response) {
         BLOCKED_UNTIL.set(BLOCKED_UNTIL.get().max(now().saturating_add(delay)));
      }
   }
   Ok(response)
}

/// Discord's own `retry_after` in milliseconds, when a 429 names one.
pub fn cooldown(response: &Response) -> Option<u64> {
   Value::parse(&response.body)
      .and_then(|body| body.get("retry_after"))
      .and_then(|value| value.number())
      .and_then(retry_after_ms)
}
