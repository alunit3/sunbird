//! `ACHIEVEMENT_IN_ACTIVITY`: OAuth authorize, proxy ticket, then the two
//! discordsays POSTs, with the grant cleanup the upstream plugin performs.

use std::cell::Cell;

use crate::{
   quest::quoted,
   sunbird::plugin::{
      discord::get,
      discord_write::WriteMethod,
      host::current_user,
      http::{
         Method as HttpMethod,
         Request as HttpRequest,
         fetch,
      },
      json::{
         Kind,
         Value,
      },
      log::{
         Level,
         write,
      },
      storage,
   },
   traffic::{
      Guard,
      send_json,
   },
};

/// Upstream's authorize body. The fake location context keeps Discord from
/// needing a real guild channel to start the OAuth flow.
const AUTHORIZE_BODY: &str = concat!(
   "{\"permissions\":\"0\",\"authorize\":true,\"integration_type\":1,",
   "\"location_context\":{\"guild_id\":\"10000\",\"channel_id\":\"10000\",\"channel_type\":10000}}",
);

/// A pending cleanup record, keyed by account and quest, so a grant created
/// before the client exited can be revoked on the next load.
const PENDING: &str = "oauth-cleanup:";

thread_local! {
   /// The id of the flow that owns the OAuth path, or 0 when the path is free.
   /// A token rather than a flag, so a flow abandoned by an account switch
   /// cannot clear the lock a newer flow took.
   static FLOW: Cell<u64> = const { Cell::new(0) };
   /// The last id handed out, so every flow gets a distinct token.
   static NEXT_FLOW: Cell<u64> = const { Cell::new(0) };
}

/// Whether an OAuth flow is running, so another achievement can wait instead
/// of opening a second grant.
pub fn busy() -> bool {
   FLOW.get() != 0
}

/// Drops the flow lock when the foreground account changes. Any flow still in
/// flight cannot send under the new account, so allowing a new one is safe;
/// its token no longer matches, so it cannot release the new lock either.
pub fn reset_busy() {
   FLOW.set(0);
}

/// Takes the OAuth path for this caller, or `None` when another flow owns it.
fn begin() -> Option<u64> {
   if FLOW.get() != 0 {
      return None;
   }
   let token = NEXT_FLOW.get().wrapping_add(1).max(1);
   NEXT_FLOW.set(token);
   FLOW.set(token);
   Some(token)
}

/// Releases the path only when `token` still owns it.
fn end(token: u64) {
   if FLOW.get() == token {
      FLOW.set(0);
   }
}

fn pending_key(account: u64, quest_id: &str) -> String {
   format!("{PENDING}{account}:{quest_id}")
}

/// Stores the pre-flow grant ids before authorizing, so cleanup survives a
/// process exit. The write must succeed: an untracked grant could never be
/// attributed later.
fn save_pending(
   account: u64,
   quest_id: &str,
   app_id: &str,
   before: &[String],
) -> Result<(), String> {
   let ids = before
      .iter()
      .map(|id| quoted(id))
      .collect::<Vec<_>>()
      .join(",");
   let body = format!("{{\"app\":{},\"before\":[{ids}]}}", quoted(app_id));
   storage::set(&pending_key(account, quest_id), &body)
      .map_err(|err| format!("could not save OAuth cleanup state: {}", err.name()))
}

/// Every pending record for `account`.
fn pending_records(account: u64) -> Vec<(String, String, Vec<String>)> {
   let prefix = format!("{PENDING}{account}:");
   storage::keys()
      .into_iter()
      .filter(|key| key.starts_with(&prefix))
      .filter_map(|key| {
         let body = Value::parse(&storage::get(&key)?)?;
         let app = text(&body, &["app"])?;
         let before = body
            .get("before")
            .map(|before| {
               before
                  .items()
                  .into_iter()
                  .filter_map(|id| id.text())
                  .collect()
            })
            .unwrap_or_default();
         Some((key, app, before))
      })
      .collect()
}

/// The stored baselines for `app_id` and the keys they came from. Using the
/// oldest snapshot keeps a grant left by an earlier failed attempt eligible
/// for deletion.
fn pending_baseline(account: u64, app_id: &str) -> (Vec<String>, Vec<String>) {
   let mut keys = Vec::new();
   let mut before = Vec::new();
   for (key, app, ids) in pending_records(account) {
      if app != app_id {
         continue;
      }
      keys.push(key);
      for id in ids {
         if !before.contains(&id) {
            before.push(id);
         }
      }
   }
   (keys, before)
}

/// A bypass that could not start because another flow owns the OAuth path, or
/// one that ran and failed.
pub enum BypassError {
   Busy,
   Failed(String),
}

/// Runs the bypass for `quest_id`/`app_id`, expecting `target` progress.
pub async fn bypass(
   quest_id: &str,
   app_id: &str,
   target: i64,
   run: u64,
) -> Result<(), BypassError> {
   let Some(token) = begin() else {
      return Err(BypassError::Busy);
   };
   let result = bypass_inner(quest_id, app_id, target, run).await;
   end(token);
   result.map_err(BypassError::Failed)
}

async fn bypass_inner(quest_id: &str, app_id: &str, target: i64, run: u64) -> Result<(), String> {
   if app_id.is_empty() || !app_id.bytes().all(|byte| byte.is_ascii_digit()) {
      return Err(format!(
         "application id {app_id:?} is not numeric, refusing the OAuth flow"
      ));
   }
   // Upstream refuses to create a grant it cannot attribute, because it
   // snapshots and revokes OAuth state around the flow.
   let Some(account) = current_user() else {
      return Err("no confirmed Discord account, refusing to create an OAuth grant".to_owned());
   };
   check_account(account, "before the grant snapshot")?;
   // Reuse the oldest stored baseline so a grant left by a previous failed
   // attempt is deleted with this one.
   let (mut keys, stored) = pending_baseline(account, app_id);
   let before = if keys.is_empty() {
      snapshot(app_id, account).await?
   } else {
      stored
   };
   save_pending(account, quest_id, app_id, &before)?;
   let own = pending_key(account, quest_id);
   if !keys.contains(&own) {
      keys.push(own);
   }
   check_account(account, "before authorization")?;
   let guard = Guard::account(run, account);
   let result = chain(quest_id, app_id, target, guard).await;
   match cleanup(app_id, &before, account, guard).await {
      Ok(()) => {
         for key in keys {
            storage::delete(&key);
         }
      },
      Err(err) => {
         write(
            Level::Warn,
            &format!(
               "orion-quests: OAuth grant cleanup for application {app_id} failed: {err}; revoke \
                the grant in Discord if it remains"
            ),
         )
      },
   }
   result
}

/// Authorize through to the progress POST. Cleanup runs after this returns,
/// success or failure, because the grant exists once authorize is attempted.
async fn chain(quest_id: &str, app_id: &str, target: i64, guard: Guard) -> Result<(), String> {
   let code = authorize(app_id, guard).await?;
   let ticket = proxy_ticket(app_id, guard).await?;
   let referrer = format!(
      "https://{app_id}.discordsays.com/?instance_id=example-cl-instance&platform=desktop&discord_proxy_ticket={ticket}"
   );
   let token = discordsays_authorize(quest_id, app_id, &code, &referrer, guard).await?;
   report_progress(quest_id, app_id, &token, target, guard).await
}

/// The signed-in account is unchanged, or an error naming the boundary.
fn check_account(account: u64, stage: &str) -> Result<(), String> {
   match current_user() {
      Some(current) if current == account => Ok(()),
      Some(_) => {
         Err(format!(
            "the Discord account changed {stage}, stopping the OAuth flow"
         ))
      },
      None => {
         Err(format!(
            "account identity is unavailable {stage}, refusing to touch OAuth state"
         ))
      },
   }
}

/// Every grant id `app_id` already held. Any read or parse failure aborts the
/// flow: without a snapshot, cleanup cannot tell new grants from old ones.
async fn snapshot(app_id: &str, account: u64) -> Result<Vec<String>, String> {
   let response = get("/oauth2/tokens".to_owned()).await?;
   check_account(account, "during the grant snapshot")?;
   if !(200..300).contains(&response.status) {
      return Err(format!(
         "could not snapshot OAuth grants: HTTP {}",
         response.status
      ));
   }
   let tokens = Value::parse(&response.body)
      .ok_or_else(|| "could not snapshot OAuth grants: body is not JSON".to_owned())?;
   if tokens.kind() != Kind::Array {
      return Err("could not snapshot OAuth grants: body is not an array".to_owned());
   }
   let mut ids = Vec::new();
   for grant in tokens.items() {
      if grant_application(&grant).as_deref() == Some(app_id)
         && let Some(id) = text(&grant, &["id"])
      {
         ids.push(id);
      }
   }
   Ok(ids)
}

/// Runs the OAuth authorize and returns the `code` from its redirect location.
async fn authorize(app_id: &str, guard: Guard) -> Result<String, String> {
   let path = format!(
      "/oauth2/authorize?response_type=code&client_id={app_id}&scope=identify%20applications.\
       commands%20applications.entitlements"
   );
   let response = send_json(
      WriteMethod::Post,
      &path,
      Some(AUTHORIZE_BODY.to_owned()),
      guard,
   )
   .await?;
   if !(200..300).contains(&response.status) {
      return Err(format!("authorize returned HTTP {}", response.status));
   }
   let location = Value::parse(&response.body)
      .and_then(|body| text(&body, &["location"]))
      .unwrap_or_default();
   code_from(&location).ok_or_else(|| "authorize returned no code".to_owned())
}

/// Exchanges the grant for the discordsays proxy ticket.
async fn proxy_ticket(app_id: &str, guard: Guard) -> Result<String, String> {
   let path = format!("/applications/{app_id}/proxy-tickets");
   let response = send_json(WriteMethod::Post, &path, Some("{}".to_owned()), guard).await?;
   if response.status == 403 && error_code(&response.body) == Some(50165) {
      return Err("quest is age-gated or delisted".to_owned());
   }
   if !(200..300).contains(&response.status) {
      return Err(format!("proxy ticket returned HTTP {}", response.status));
   }
   Value::parse(&response.body)
      .and_then(|body| text(&body, &["ticket"]))
      .ok_or_else(|| "proxy ticket missing".to_owned())
}

/// Authorizes the activity session and returns the token it hands back.
async fn discordsays_authorize(
   quest_id: &str,
   app_id: &str,
   code: &str,
   referrer: &str,
   guard: Guard,
) -> Result<String, String> {
   guard.check()?;
   let response = fetch(HttpRequest {
      method:  HttpMethod::Post,
      url:     format!("https://{app_id}.discordsays.com/.proxy/acf/authorize"),
      headers: vec![
         ("X-Auth-Token".to_owned(), String::new()),
         ("X-Discord-Quest-ID".to_owned(), quest_id.to_owned()),
         ("Referer".to_owned(), referrer.to_owned()),
         ("Content-Type".to_owned(), "application/json".to_owned()),
      ],
      body:    Some(format!("{{\"code\":{}}}", quoted(code)).into_bytes()),
   })
   .await?;
   guard.check()?;
   if !(200..300).contains(&response.status) {
      return Err(format!(
         "discordsays authorize returned HTTP {}",
         response.status
      ));
   }
   let body = String::from_utf8_lossy(&response.body);
   Value::parse(&body)
      .and_then(|body| text(&body, &["token"]))
      .ok_or_else(|| "discordsays authorize returned no token".to_owned())
}

/// Reports the target progress for the quest.
async fn report_progress(
   quest_id: &str,
   app_id: &str,
   token: &str,
   target: i64,
   guard: Guard,
) -> Result<(), String> {
   guard.check()?;
   let response = fetch(HttpRequest {
      method:  HttpMethod::Post,
      url:     format!("https://{app_id}.discordsays.com/.proxy/acf/quest/progress"),
      headers: vec![
         ("X-Auth-Token".to_owned(), token.to_owned()),
         ("Content-Type".to_owned(), "application/json".to_owned()),
      ],
      body:    Some(
         format!(
            "{{\"progress\":{target},\"quest_id\":{}}}",
            quoted(quest_id)
         )
         .into_bytes(),
      ),
   })
   .await?;
   guard.check()?;
   if !(200..300).contains(&response.status) {
      return Err(format!(
         "discordsays progress returned HTTP {}",
         response.status
      ));
   }
   Ok(())
}

/// Deletes the grants that appeared since `before`. Every failure is returned
/// so the caller can name the application whose grant may remain.
async fn cleanup(
   app_id: &str,
   before: &[String],
   account: u64,
   guard: Guard,
) -> Result<(), String> {
   check_account(account, "before cleanup")?;
   let response = get("/oauth2/tokens".to_owned())
      .await
      .map_err(|err| format!("could not list OAuth grants: {err}"))?;
   if !(200..300).contains(&response.status) {
      return Err(format!(
         "could not list OAuth grants: HTTP {}",
         response.status
      ));
   }
   let tokens = Value::parse(&response.body)
      .ok_or_else(|| "could not list OAuth grants: body is not JSON".to_owned())?;
   if tokens.kind() != Kind::Array {
      return Err("could not list OAuth grants: body is not an array".to_owned());
   }
   check_account(account, "after listing")?;
   let mut failures = Vec::new();
   for grant in tokens.items() {
      if grant_application(&grant).as_deref() != Some(app_id) {
         continue;
      }
      let Some(id) = text(&grant, &["id"]) else {
         continue;
      };
      if before.contains(&id) {
         continue;
      }
      check_account(account, "before a delete")?;
      let path = format!("/oauth2/tokens/{id}");
      match send_json(WriteMethod::Delete, &path, None, guard).await {
         Ok(answer) if (200..300).contains(&answer.status) => {},
         Ok(answer) => failures.push(format!("{id} returned HTTP {}", answer.status)),
         Err(err) => failures.push(format!("{id}: {err}")),
      }
   }
   if failures.is_empty() {
      Ok(())
   } else {
      Err(format!(
         "could not revoke {} grant(s): {}",
         failures.len(),
         failures.join(", ")
      ))
   }
}

/// Retries cleanup records left by a previous session, grouped by application.
pub async fn retry_pending() {
   let Some(account) = current_user() else {
      return;
   };
   let Some(token) = begin() else {
      return;
   };
   retry_pending_inner(account).await;
   end(token);
}

async fn retry_pending_inner(account: u64) {
   let records = pending_records(account);
   if records.is_empty() {
      return;
   }
   let mut apps: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
   for (key, app, ids) in records {
      if let Some((_, keys, before)) = apps.iter_mut().find(|(name, ..)| *name == app) {
         keys.push(key);
         for id in ids {
            if !before.contains(&id) {
               before.push(id);
            }
         }
      } else {
         apps.push((app, vec![key], ids));
      }
   }
   let run = crate::generation();
   for (app, keys, before) in apps {
      if crate::generation() != run {
         return;
      }
      let guard = Guard::account(run, account);
      match cleanup(&app, &before, account, guard).await {
         Ok(()) => {
            for key in keys {
               storage::delete(&key);
            }
            crate::log_info(&format!(
               "removed leftover OAuth grant for application {app}"
            ));
         },
         Err(err) => {
            write(
               Level::Warn,
               &format!("orion-quests: retrying OAuth cleanup for application {app}: {err}"),
            )
         },
      }
   }
}

/// The application a grant belongs to, as `application.id` or `application_id`.
fn grant_application(grant: &Value) -> Option<String> {
   text(grant, &["application", "id"]).or_else(|| text(grant, &["application_id"]))
}

/// The `code` query parameter of a redirect location, undecoded.
fn code_from(location: &str) -> Option<String> {
   let (_, query) = location.split_once('?')?;
   query
      .split('&')
      .find_map(|pair| pair.strip_prefix("code="))
      .filter(|code| !code.is_empty())
      .map(str::to_owned)
}

/// The numeric `code` of a JSON error body.
fn error_code(body: &str) -> Option<i64> {
   Value::parse(body)?.get("code")?.integer()
}

fn field(value: &Value, path: &[&str]) -> Option<Value> {
   let (first, rest) = path.split_first()?;
   let next = value.get(first)?;
   if rest.is_empty() {
      Some(next)
   } else {
      field(&next, rest)
   }
}

fn text(value: &Value, path: &[&str]) -> Option<String> {
   field(value, path)?.text().filter(|text| !text.is_empty())
}
