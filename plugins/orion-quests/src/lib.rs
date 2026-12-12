//! OrionQuests for Sunbird: enrolls quests, advances the REST-completable
//! task types, and claims rewards. Ported from nyxxbit/discord-quest-completer
//! (MIT, Copyright (c) 2026 Gabriel Bertolassi, Copyright (c) 2026 nyxxbit).

use std::{
   cell::{
      Cell,
      RefCell,
   },
   future::Future,
   pin::Pin,
   task::Poll,
};

use exports::sunbird::plugin::ui_handler;
use sunbird::plugin::{
   commands::{
      Argument,
      Command,
      Outcome,
      Parameter,
      ParameterKind,
      Value as CommandValue,
      declare,
   },
   host::{
      defer,
      now,
      sleep,
   },
   log::{
      Level,
      write,
   },
   types::Place,
   ui::{
      Panel,
      PanelButton,
      PanelProgress,
      UserPanel,
      add_user_panel,
      toast,
   },
};

mod achievement;
mod quest;
mod traffic;

/// How often the quest list is refetched.
const SCAN_MS: u64 = 30_000;
/// Upstream's per-task failure cap.
const MAX_FAILURES: u32 = 5;
/// How many terminal beats Discord may fail to confirm before the row settles
/// as incomplete, so a claim is never sent on a locally advanced clock.
const TERMINAL_WAITS: u32 = 5;
/// Upstream's slider ranges: game 1 to 3, video 1 to 4.
const MAX_GAME_CONCURRENCY: usize = 3;
const MAX_VIDEO_CONCURRENCY: usize = 4;
/// How many characters of a quest name fit in the panel's subtitle.
const PANEL_NAME: usize = 22;

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Command,
   Tick,
   Panel,
   Cleanup,
}

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "autoStart",
      title = "Start on load",
      description = "Run the engine as soon as the plugin loads",
      default = false
   )]
   auto_start:          bool,
   #[setting(
      key = "autoEnroll",
      title = "Enroll quests",
      description = "Accept quests before running them",
      default = true
   )]
   auto_enroll:         bool,
   #[setting(
      key = "orbQuestsOnly",
      title = "Orb quests only",
      description = "Leave quests without an Orb reward alone",
      default = false
   )]
   orb_quests_only:     bool,
   #[setting(
      key = "gameConcurrency",
      title = "Parallel game quests",
      description = "How many activity and achievement quests run at once (1-3; 1 is safest)",
      default = 1.0
   )]
   game_concurrency:    f64,
   #[setting(
      key = "videoConcurrency",
      title = "Parallel video quests",
      description = "How many video quests run at once (1-4; higher finishes faster)",
      default = 2.0
   )]
   video_concurrency:   f64,
   #[setting(
      key = "tryToClaimReward",
      title = "Claim rewards",
      description = "Claim a quest automatically once it completes, which can show a captcha",
      default = false
   )]
   try_to_claim_reward: bool,
   #[setting(
      key = "achievementBypass",
      title = "Achievement bypass",
      description = "Use the OAuth and discordsays path for achievement quests that refuse \
                     heartbeats",
      default = false
   )]
   achievement_bypass:  bool,
   #[setting(
      key = "verbose",
      title = "Verbose log",
      description = "Log each task write",
      default = false
   )]
   verbose:             bool,
   #[setting(
      key = "notify",
      title = "Notify",
      description = "Toast when a quest completes",
      default = true
   )]
   notify:              bool,
}

#[derive(Clone)]
struct Active {
   id:            String,
   name:          String,
   key:           String,
   target:        i64,
   app_id:        Option<String>,
   kind:          quest::Kind,
   /// Orb reward count, so "Orb quests only" applies to queued work too.
   orb:           i64,
   /// Whether this quest holds a lane slot for its whole run, as upstream's
   /// scheduler lanes do. Clearing it on pause or stop lets a waiting quest in.
   started:       bool,
   progress:      i64,
   next_due:      u64,
   last_post:     u64,
   failures:      u32,
   /// How many terminal beats went out without Discord confirming completion.
   terminal_wait: u32,
   done:          bool,
   completed:     bool,
   claimed:       bool,
   /// A captcha or a terminal claim error: automatic claims wait for the user.
   claim_waiting: bool,
   /// When a retryable claim failure may be tried again.
   claim_after:   u64,
   sealed:        Option<String>,
   bypass_tried:  bool,
   note:          String,
}

thread_local! {
   static RUNNING: Cell<bool> = const { Cell::new(false) };
   /// Bumped by start, stop, and account switches. A tick keeps the value it
   /// began with and every write checks it, so a stopped tick cannot send.
   static GENERATION: Cell<u64> = const { Cell::new(0) };
   static ACTIVE: RefCell<Vec<Active>> = const { RefCell::new(Vec::new()) };
   static PAUSED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
   static SKIPPED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
   static STREAM_KEY: RefCell<Option<String>> = const { RefCell::new(None) };
   /// When Discord's enroll route may be tried again, in epoch milliseconds.
   static ENROLL_AFTER: Cell<u64> = const { Cell::new(0) };
   static LAST_SCAN: Cell<u64> = const { Cell::new(0) };
   static SCANNED: Cell<usize> = const { Cell::new(0) };
   static WITH_TASKS: Cell<usize> = const { Cell::new(0) };
   static RUNNABLE: Cell<usize> = const { Cell::new(0) };
   static ENROLLED: Cell<usize> = const { Cell::new(0) };
   static CLAIMED: Cell<usize> = const { Cell::new(0) };
   static COMMAND: RefCell<Option<Command>> = const { RefCell::new(None) };
   /// The status card above the account row, present for the plugin's lifetime.
   static PANEL: RefCell<Option<UserPanel>> = const { RefCell::new(None) };
   /// Until when the debug preview keeps the card up, in epoch milliseconds.
   static PREVIEW_UNTIL: Cell<u64> = const { Cell::new(0) };
   /// Whether the card is currently on screen, so idle ticks skip the host.
   static PANEL_SHOWN: Cell<bool> = const { Cell::new(false) };
}

fn log(level: Level, text: &str) {
   write(level, &format!("orion-quests: {text}"));
}

/// The current run generation, read by the traffic guard.
pub(crate) fn generation() -> u64 {
   GENERATION.get()
}

pub(crate) fn log_info(text: &str) {
   log(Level::Info, text);
}

fn jitter(span: u64) -> u64 {
   // Deterministic, so a tick loop never needs a random source.
   (now() / 997) % span.max(1)
}

fn paused(id: &str) -> bool {
   PAUSED.with_borrow(|paused| paused.iter().any(|item| item == id))
}

/// Resolves a quest selector to the queued quests it names: an exact id, or a
/// case-insensitive part of a name. Both pause and resume use this, so a quest
/// paused by a name fragment can be resumed by its id. `settled` includes rows
/// that are done, which a manual claim needs.
fn resolve_quests(selector: &str, settled: bool) -> Vec<(String, String)> {
   let selector = selector.trim();
   let needle = selector.to_lowercase();
   ACTIVE.with_borrow(|active_list| {
      active_list
         .iter()
         .filter(|active| {
            (settled || !active.done)
               && (active.id == selector || active.name.to_lowercase().contains(&needle))
         })
         .map(|active| (active.id.clone(), active.name.clone()))
         .collect()
   })
}

fn skipped(id: &str) -> bool {
   SKIPPED.with_borrow(|skipped| skipped.iter().any(|item| item == id))
}

fn progress_of(quest: &quest::Quest, key: &str) -> i64 {
   quest
      .progress
      .iter()
      .find(|(name, _)| name == key)
      .map_or(0, |(_, value)| *value)
}

/// Channel membership rarely changes, and building a key may walk 20 guilds,
/// so one success is reused for the session.
async fn cached_stream_key() -> Result<String, String> {
   if let Some(key) = STREAM_KEY.with_borrow(Clone::clone) {
      return Ok(key);
   }
   let key = quest::stream_key().await?;
   STREAM_KEY.with_borrow_mut(|slot| *slot = Some(key.clone()));
   Ok(key)
}

fn store(active: Active) {
   ACTIVE.with_borrow_mut(|active_list| {
      if let Some(slot) = active_list.iter_mut().find(|item| item.id == active.id) {
         // Stopping or pausing while a write is in flight clears the lane slot;
         // the finished write's stale snapshot must not take it back.
         let started = slot.started;
         *slot = active;
         slot.started = started;
      }
   });
}

/// Stores `active` and releases its lane, for a quest that has to wait on a
/// setting or on another task instead of holding a slot.
fn park(active: Active) {
   ACTIVE.with_borrow_mut(|active_list| {
      if let Some(slot) = active_list.iter_mut().find(|item| item.id == active.id) {
         *slot = active;
         slot.started = false;
      }
   });
}

fn done(id: &str, note: &str, completed: bool) {
   ACTIVE.with_borrow_mut(|active_list| {
      if let Some(active) = active_list.iter_mut().find(|item| item.id == id) {
         active.done = true;
         active.completed |= completed;
         active.note = note.to_owned();
      }
   });
}

fn status_text() -> String {
   let running = RUNNING.get();
   let scanned = SCANNED.get();
   let mut lines = vec![
      format!(
         "OrionQuests is {}",
         if running { "running" } else { "stopped" }
      ),
      format!(
         "{scanned} quests in the last scan ({} with tasks, {} runnable, {} enrolled)",
         WITH_TASKS.get(),
         RUNNABLE.get(),
         ENROLLED.get()
      ),
   ];
   ACTIVE.with_borrow(|active_list| {
      if active_list.is_empty() {
         lines.push("Nothing queued.".to_owned());
      }
      for active in active_list {
         let state = if active.done {
            active.note.clone()
         } else if paused(&active.id) {
            "paused".to_owned()
         } else {
            format!("{} of {}", active.progress, active.target)
         };
         lines.push(format!("{}: {state}", active.name));
      }
   });
   let paused = PAUSED.with_borrow(|paused| paused.clone());
   if !paused.is_empty() {
      let names = paused
         .iter()
         .map(|id| {
            ACTIVE.with_borrow(|active_list| {
               active_list
                  .iter()
                  .find(|active| &active.id == id)
                  .map_or_else(|| id.clone(), |active| active.name.clone())
            })
         })
         .collect::<Vec<_>>();
      lines.push(format!("Paused: {}", names.join(", ")));
   }
   lines.join("\n")
}

fn percent(progress: i64, target: i64) -> i64 {
   if target <= 0 {
      100
   } else {
      let clamped = i128::from(progress.clamp(0, target));
      let pct = clamped * 100 / i128::from(target);
      i64::try_from(pct).unwrap_or(100)
   }
}

fn shortened(name: &str, limit: usize) -> String {
   if name.chars().count() <= limit {
      return name.to_owned();
   }
   let mut short = name.chars().take(limit).collect::<String>();
   short.push_str("...");
   short
}

/// What the status card shows: the unfinished count, the nearest quest, and
/// overall completion. Tasks this plugin cannot drive are left out.
#[expect(
   clippy::cast_precision_loss,
   reason = "the panel bar takes a fraction of a small quest count"
)]
fn panel_view() -> Panel {
   let mut total = 0usize;
   let mut settled = 0usize;
   let mut paused_count = 0usize;
   let mut lead: Option<(String, i64)> = None;
   ACTIVE.with_borrow(|active_list| {
      for active in active_list {
         if matches!(
            active.kind,
            quest::Kind::Game | quest::Kind::Stream | quest::Kind::Unsupported
         ) {
            continue;
         }
         total += 1;
         if active.done {
            settled += 1;
            continue;
         }
         if paused(&active.id) {
            paused_count += 1;
            continue;
         }
         let pct = percent(active.progress, active.target);
         if lead.as_ref().is_none_or(|(_, best)| pct > *best) {
            lead = Some((active.name.clone(), pct));
         }
      }
   });
   let left = total.saturating_sub(settled);
   let mut subtitle = if total == 0 {
      "No quests queued.".to_owned()
   } else if left == 0 {
      "All quests finished.".to_owned()
   } else if paused_count == left {
      format!("{left} paused.")
   } else {
      format!("{left} left, {settled} done")
   };
   if let Some((name, pct)) = lead {
      subtitle.push('\n');
      subtitle.push_str(&format!("{} {pct}%", shortened(&name, PANEL_NAME)));
      if left > 1 {
         subtitle.push_str(&format!(" (+{} more)", left - 1));
      }
   }
   Panel {
      image: None,
      title: "OrionQuests running".to_owned(),
      subtitle,
      progress: (total > 0).then(|| {
         PanelProgress {
            value: settled as f32 / total as f32,
            start: format!("{settled} done"),
            end:   format!("{total} quests"),
         }
      }),
      buttons: vec![PanelButton {
         tag:    Hook::Panel.into(),
         label:  "Stop".to_owned(),
         icon:   None,
         active: false,
      }],
   }
}

fn preview_view() -> Panel {
   let mut panel = panel_view();
   panel.title = "OrionQuests preview".to_owned();
   if panel.progress.is_none() {
      panel.subtitle = "Status card preview\nStart with /orion start".to_owned();
   }
   panel
}

fn draw_panel() {
   let running = RUNNING.get();
   let preview = !running && now() < PREVIEW_UNTIL.get();
   let visible = running || preview;
   if !visible && !PANEL_SHOWN.get() {
      return;
   }
   PANEL_SHOWN.set(visible);
   PANEL.with_borrow(|panel| {
      let Some(panel) = panel else {
         return;
      };
      if running {
         panel.update(Some(&panel_view()));
      } else if preview {
         panel.update(Some(&preview_view()));
      } else {
         panel.update(None);
      }
   });
}

fn start() {
   GENERATION.set(GENERATION.get().wrapping_add(1));
   RUNNING.set(true);
   PREVIEW_UNTIL.set(0);
   defer(Hook::Cleanup.into(), 0);
   draw_panel();
}

fn stop() {
   GENERATION.set(GENERATION.get().wrapping_add(1));
   RUNNING.set(false);
   PREVIEW_UNTIL.set(0);
   ACTIVE.with_borrow_mut(|active_list| {
      for active in active_list {
         active.started = false;
      }
   });
   draw_panel();
}

/// Drops everything derived from the previous account. The host keeps the
/// session and sends `account_switched` instead of a fresh load, so a queued
/// completion from the old account must not be claimed with the new one.
fn reset_for_account() {
   GENERATION.set(GENERATION.get().wrapping_add(1));
   RUNNING.set(false);
   PREVIEW_UNTIL.set(0);
   ACTIVE.with_borrow_mut(Vec::clear);
   PAUSED.with_borrow_mut(Vec::clear);
   SKIPPED.with_borrow_mut(Vec::clear);
   STREAM_KEY.with_borrow_mut(|key| *key = None);
   ENROLL_AFTER.set(0);
   LAST_SCAN.set(0);
   SCANNED.set(0);
   WITH_TASKS.set(0);
   RUNNABLE.set(0);
   ENROLLED.set(0);
   CLAIMED.set(0);
   achievement::reset_busy();
   draw_panel();
   log(
      Level::Info,
      "account changed, cleared quest state; run /orion start to resume",
   );
}

async fn refresh(run: u64) -> Result<(), String> {
   let quests = quest::fetch().await?;
   if generation() != run {
      return Ok(());
   }
   let options = Options::load();
   let stamp = now();
   SCANNED.set(quests.len());
   LAST_SCAN.set(stamp);

   let mut with_tasks = 0usize;
   let mut runnable = 0usize;
   let mut enrolled_count = 0usize;
   let mut claimed_count = 0usize;
   let mut ready = Vec::new();
   for quest in &quests {
      if !quest.tasks.is_empty() {
         with_tasks += 1;
      }
      if quest.enrolled {
         enrolled_count += 1;
      }
      if quest.claimed {
         claimed_count += 1;
      }
      if quest.claimed || skipped(&quest.id) || paused(&quest.id) {
         continue;
      }
      let Some(task) = quest::pick(quest) else {
         continue;
      };
      if options.orb_quests_only && quest.orb <= 0 {
         continue;
      }
      // A console or in-game task has no automatable path. Keep a row so
      // `/orion status` names the reason, but never enroll it.
      if matches!(
         task.kind,
         quest::Kind::Game | quest::Kind::Stream | quest::Kind::Unsupported
      ) {
         ready.push(quest.id.clone());
         continue;
      }
      runnable += 1;
      let mut enrolled = quest.enrolled;
      if !enrolled && options.auto_enroll {
         // Discord's enroll route is one shared bucket. A 429 answers for every
         // quest, so wait out its `retry_after` without holding up the scan or
         // the quests already enrolled.
         if now() < ENROLL_AFTER.get() {
            continue;
         }
         if generation() != run {
            return Ok(());
         }
         let answer = quest::enroll(quest, options.verbose, run).await;
         if generation() != run {
            return Ok(());
         }
         match answer {
            Ok(response) if (200..300).contains(&response.status) => enrolled = true,
            Ok(response) if matches!(response.status, 403 | 404 | 410) => {
               SKIPPED.with_borrow_mut(|skipped| skipped.push(quest.id.clone()));
               continue;
            },
            Ok(response) if response.status == 429 => {
               let wait = traffic::cooldown(&response).unwrap_or(60_000);
               ENROLL_AFTER.set(now() + wait);
               log(
                  Level::Warn,
                  &format!(
                     "enroll {}: rate limited, next enroll in {}s",
                     quest.name,
                     wait.div_ceil(1_000)
                  ),
               );
               continue;
            },
            Ok(response) => {
               log(
                  Level::Warn,
                  &format!("enroll {} returned HTTP {}", quest.name, response.status),
               );
            },
            Err(err) => log(Level::Warn, &format!("enroll {}: {err}", quest.name)),
         }
      }
      if enrolled {
         ready.push(quest.id.clone());
      }
   }

   ACTIVE.with_borrow_mut(|active_list| {
      // A settled row is history, not state: drop it once the quest leaves the
      // list, unless a claim is still pending.
      active_list.retain(|item| {
         quests.iter().any(|quest| quest.id == item.id)
            || (options.try_to_claim_reward
               && item.done
               && item.completed
               && !item.claimed
               && !item.claim_waiting)
      });
      for (index, quest) in quests.iter().enumerate() {
         let task = quest::pick(quest);
         let progress = task
            .as_ref()
            .map_or(0, |task| progress_of(quest, &task.key));
         let blocked = task.as_ref().and_then(|task| {
            match task.kind {
               quest::Kind::Game | quest::Kind::Stream => {
                  Some("needs game presence, which this plugin cannot send")
               },
               quest::Kind::Unsupported => Some("this task type has no automatable path"),
               _ => None,
            }
         });
         if let Some(position) = active_list.iter().position(|item| item.id == quest.id) {
            let active = &mut active_list[position];
            // Update facts only. `started` belongs to the live scheduler, so a
            // pause or stop that ran during the scan is never undone here.
            active.name = quest.name.clone();
            active.orb = quest.orb;
            if options.orb_quests_only && quest.orb <= 0 && !active.done {
               // Turning Orb-only on parks queued non-Orb work instead of
               // letting it keep a lane or a pending claim.
               active.started = false;
               active.note = "not an Orb quest".to_owned();
            }
            if let Some(task) = &task {
               active.key = task.key.clone();
               active.target = task.target;
               active.app_id = task.app_id.clone();
               active.kind = task.kind;
               active.progress = active.progress.max(progress);
            }
            if quest.sealed.is_some() {
               active.sealed = quest.sealed.clone();
            }
            if quest.completed {
               if !active.completed && !active.claimed {
                  active.note = "completed".to_owned();
               }
               active.completed = true;
               active.done = true;
            }
            if quest.claimed {
               active.claimed = true;
               active.claim_waiting = false;
               active.claim_after = 0;
               active.note = "claimed".to_owned();
            }
            if let Some(reason) = blocked
               && !active.completed
            {
               active.done = true;
               active.note = reason.to_owned();
            }
            continue;
         }
         if quest.claimed || !ready.contains(&quest.id) {
            continue;
         }
         let Some(task) = task else {
            continue;
         };
         if options.orb_quests_only && quest.orb <= 0 {
            continue;
         }
         let note = if quest.completed {
            "completed".to_owned()
         } else if let Some(reason) = blocked {
            reason.to_owned()
         } else {
            String::new()
         };
         active_list.push(Active {
            id: quest.id.clone(),
            name: quest.name.clone(),
            key: task.key,
            target: task.target,
            app_id: task.app_id,
            kind: task.kind,
            orb: quest.orb,
            started: false,
            progress,
            next_due: if quest.completed || blocked.is_some() {
               u64::MAX
            } else {
               stamp + 1_500 + (index as u64 % 3) * 1_200
            },
            last_post: stamp,
            failures: 0,
            terminal_wait: 0,
            done: quest.completed || blocked.is_some(),
            completed: quest.completed,
            claimed: quest.claimed,
            claim_waiting: false,
            claim_after: 0,
            sealed: quest.sealed.clone(),
            bypass_tried: false,
            note,
         });
      }
   });
   WITH_TASKS.set(with_tasks);
   RUNNABLE.set(runnable);
   ENROLLED.set(enrolled_count);
   CLAIMED.set(claimed_count);
   let queued = ACTIVE.with_borrow(Vec::len);
   log(
      Level::Info,
      &format!(
         "scan: {} quests, {with_tasks} with tasks, {runnable} runnable, {enrolled_count} \
          enrolled, {claimed_count} claimed, {queued} queued",
         quests.len()
      ),
   );
   if with_tasks == 0
      && !quests.is_empty()
      && let Some(sample) = quest::first_config()
   {
      log(Level::Warn, &format!("scan sample: {sample}"));
   }
   Ok(())
}

async fn claim_done(run: u64, force: bool, only: Option<Vec<String>>) {
   let options = Options::load();
   if !force && !options.try_to_claim_reward {
      return;
   }
   let stamp = now();
   let pending = ACTIVE.with_borrow(|active_list| {
      active_list
         .iter()
         .filter(|item| {
            item.done
               && item.completed
               && !item.claimed
               && !item.claim_waiting
               && item.claim_after <= stamp
               && only.as_ref().is_none_or(|ids| ids.contains(&item.id))
               && (force || !options.orb_quests_only || item.orb > 0)
         })
         .cloned()
         .collect::<Vec<_>>()
   });
   for active in pending {
      if generation() != run {
         return;
      }
      let quest = quest::Quest {
         id:        active.id.clone(),
         name:      active.name.clone(),
         app_id:    active.app_id.clone(),
         enrolled:  true,
         completed: true,
         claimed:   false,
         orb:       active.orb,
         tasks:     Vec::new(),
         progress:  Vec::new(),
         sealed:    active.sealed.clone(),
      };
      let answer = quest::claim(&quest, run).await;
      if generation() != run {
         return;
      }
      match answer {
         Ok(claim) if claim.claimed => {
            ACTIVE.with_borrow_mut(|active_list| {
               if let Some(item) = active_list.iter_mut().find(|item| item.id == active.id) {
                  item.claimed = true;
                  item.claim_waiting = false;
                  item.claim_after = 0;
                  item.note = "claimed".to_owned();
               }
            });
            if Options::load().notify {
               toast(&format!("OrionQuests claimed {}", active.name));
            }
         },
         Ok(claim) if claim.captcha => {
            set_claim(
               &active.id,
               true,
               0,
               "claim needs a captcha; solve it in Discord or run /orion claim",
            );
         },
         Ok(claim) if matches!(claim.status, 408 | 429 | 500 | 502 | 503 | 504) => {
            set_claim(
               &active.id,
               false,
               stamp + 60_000,
               claim
                  .message
                  .as_deref()
                  .unwrap_or("claim failed, retrying shortly"),
            );
         },
         Ok(claim) => {
            set_claim(
               &active.id,
               true,
               0,
               claim.message.as_deref().unwrap_or("claim failed"),
            )
         },
         Err(err) => set_claim(&active.id, false, stamp + 60_000, &err),
      }
   }
}

/// Parks a claim until the user acts, or until `after` for a retryable error.
fn set_claim(id: &str, waiting: bool, after: u64, note: &str) {
   ACTIVE.with_borrow_mut(|active_list| {
      if let Some(item) = active_list.iter_mut().find(|item| item.id == id) {
         item.claim_waiting = waiting;
         item.claim_after = after;
         item.note = note.to_owned();
      }
   });
}

/// A rejected achievement heartbeat, or no channel to build a stream key
/// from, means Discord will not credit beats: upstream falls through to the
/// OAuth bypass instead of counting a failure.
async fn achievement_fallback(active: &Active, bypass: bool, reason: &str, run: u64) {
   if !bypass {
      // Leave the quest queued instead of dropping it, but without a lane:
      // otherwise it blocks every activity quest behind it at the default
      // game concurrency of one.
      let mut next = active.clone();
      next.next_due = now() + 60_000;
      next.note = format!("{reason}; enable the achievement bypass");
      park(next);
      return;
   }
   if active.bypass_tried {
      done(&active.id, "the achievement bypass failed before", false);
      return;
   }
   if achievement::busy() {
      let mut next = active.clone();
      next.next_due = now() + 15_000;
      next.note = "waiting for another achievement bypass to finish".to_owned();
      park(next);
      return;
   }
   let Some(app_id) = active.app_id.clone() else {
      done(&active.id, "achievement quest has no application", false);
      return;
   };
   let mut next = active.clone();
   next.bypass_tried = true;
   store(next);
   match achievement::bypass(&active.id, &app_id, active.target, run).await {
      Ok(()) => {
         done(
            &active.id,
            &format!("achievement bypassed ({})", active.name),
            true,
         );
         if Options::load().notify {
            toast(&format!("OrionQuests completed {}", active.name));
         }
      },
      Err(achievement::BypassError::Busy) => {
         let mut next = active.clone();
         next.bypass_tried = false;
         next.next_due = now() + 15_000;
         next.note = "waiting for another achievement bypass to finish".to_owned();
         park(next);
      },
      Err(achievement::BypassError::Failed(err)) => {
         if generation() != run {
            // The flow was abandoned by a stop or account switch, not by a
            // real failure; let a later run try again.
            ACTIVE.with_borrow_mut(|active_list| {
               if let Some(item) = active_list.iter_mut().find(|item| item.id == active.id) {
                  item.bypass_tried = false;
               }
            });
            return;
         }
         done(&active.id, &err, false);
      },
   }
}

/// Marks a quest complete from a server response or a confirming scan.
fn settle(active: &mut Active, notify: bool) {
   active.done = true;
   active.completed = true;
   active.note = "completed".to_owned();
   active.terminal_wait = 0;
   if notify {
      toast(&format!("OrionQuests completed {}", active.name));
   }
}

/// Applies one successful heartbeat. Completion comes only from Discord's
/// `completed` signal or from a server-reported value at the target, never
/// from the locally advanced clock.
fn beat(active: &Active, stamp: u64, progress: &quest::Progress, notify: bool) -> Active {
   let mut next = active.clone();
   next.last_post = stamp;
   next.next_due = stamp + 19_000 + jitter(3_000);
   let credited = progress.value;
   if let Some(value) = credited {
      next.progress = next.progress.max(value);
      next.failures = 0;
   } else {
      next.failures += 1;
   }
   if progress.completed || credited.is_some_and(|value| value >= next.target) {
      settle(&mut next, notify);
   } else if next.progress >= next.target {
      next.terminal_wait = next.terminal_wait.saturating_add(1);
      next.next_due = stamp + 6_000;
      next.note = "waiting for Discord to confirm completion".to_owned();
      if next.terminal_wait > TERMINAL_WAITS {
         next.done = true;
         next.note = "Discord did not confirm completion".to_owned();
      }
   } else if next.failures >= MAX_FAILURES {
      next.done = true;
      next.note = "Discord stopped crediting heartbeats".to_owned();
   } else {
      next.note.clear();
   }
   next
}

/// A failed terminal beat leaves the quest unconfirmed; retry briefly so a
/// scan can settle it, then give up instead of claiming on a guess.
fn beat_failed(active: &Active, stamp: u64, reason: &str) -> Active {
   let mut next = active.clone();
   next.failures += 1;
   next.next_due = stamp + 6_000;
   next.note = format!("{reason}; waiting for Discord to confirm completion");
   if next.failures >= MAX_FAILURES {
      next.done = true;
      next.note = format!("gave up waiting for completion: {reason}");
   }
   next
}

async fn process(index: usize, stamp: u64, run: u64) {
   let Some(active) = ACTIVE.with_borrow(|active_list| active_list.get(index).cloned()) else {
      return;
   };
   if active.done || active.next_due > stamp || paused(&active.id) {
      return;
   }
   let options = Options::load();
   if options.orb_quests_only && active.orb <= 0 {
      return;
   }
   match active.kind {
      quest::Kind::Video => {
         let timestamp = (active.progress as f64
            + (stamp.saturating_sub(active.last_post) as f64) / 1000.0)
            .min(active.target as f64);
         if options.verbose {
            log(
               Level::Info,
               &format!("video {} at {timestamp:.1}s", active.name),
            );
         }
         let answer = quest::video(&active.id, &active.key, timestamp, run).await;
         if generation() != run {
            return;
         }
         match answer {
            Ok(progress) if (200..300).contains(&progress.status) => {
               let mut next = active.clone();
               next.last_post = stamp;
               next.next_due = stamp + 7_000 + jitter(2_500);
               let credited = progress.value;
               if let Some(value) = credited {
                  next.progress = next.progress.max(value);
                  next.failures = 0;
               } else {
                  next.failures += 1;
                  next.note = "Discord did not credit this video update".to_owned();
               }
               if progress.completed || credited.is_some_and(|value| value >= next.target) {
                  settle(&mut next, options.notify);
               } else if next.failures >= MAX_FAILURES {
                  next.done = true;
                  next.note = "Discord did not confirm video progress".to_owned();
               }
               store(next);
            },
            Ok(progress) => fail(active, stamp, &format!("video HTTP {}", progress.status)),
            Err(err) => fail(active, stamp, &err),
         }
      },
      quest::Kind::Activity => {
         let answer = cached_stream_key().await;
         if generation() != run {
            return;
         }
         let stream_key = match answer {
            Ok(key) => key,
            Err(err) => {
               fail(active, stamp, &err);
               return;
            },
         };
         let terminal = active.progress >= active.target;
         if options.verbose {
            log(
               Level::Info,
               &format!("heartbeat {} ({terminal})", active.name),
            );
         }
         let answer = quest::heartbeat(
            &active.id,
            &active.key,
            &stream_key,
            active.app_id.as_deref(),
            terminal,
            run,
         )
         .await;
         if generation() != run {
            return;
         }
         match answer {
            Ok(progress) if (200..300).contains(&progress.status) => {
               store(beat(&active, stamp, &progress, options.notify));
            },
            Ok(progress) => {
               if terminal {
                  store(beat_failed(
                     &active,
                     stamp,
                     &format!("terminal heartbeat HTTP {}", progress.status),
                  ));
               } else {
                  fail(
                     active,
                     stamp,
                     &format!("heartbeat HTTP {}", progress.status),
                  );
               }
            },
            Err(err) => {
               if terminal {
                  store(beat_failed(&active, stamp, &err));
               } else {
                  fail(active, stamp, &err);
               }
            },
         }
      },
      quest::Kind::Achievement => {
         let answer = cached_stream_key().await;
         if generation() != run {
            return;
         }
         let stream_key = match answer {
            Ok(key) => key,
            Err(err) => {
               achievement_fallback(&active, options.achievement_bypass, &err, run).await;
               return;
            },
         };
         let terminal = active.progress >= active.target;
         let answer = quest::heartbeat(
            &active.id,
            &active.key,
            &stream_key,
            active.app_id.as_deref(),
            terminal,
            run,
         )
         .await;
         if generation() != run {
            return;
         }
         match answer {
            Ok(progress) if (200..300).contains(&progress.status) => {
               let next = beat(&active, stamp, &progress, options.notify);
               // A target reached but unconfirmed waits for Discord; a task
               // that never credited a heartbeat has no terminal beat to send,
               // so only that case falls through to the bypass.
               if next.done && !next.completed && next.progress < next.target {
                  achievement_fallback(&active, options.achievement_bypass, &next.note, run).await;
               } else {
                  store(next);
               }
            },
            Ok(progress) => {
               if terminal {
                  store(beat_failed(
                     &active,
                     stamp,
                     &format!("heartbeat HTTP {}", progress.status),
                  ));
               } else if matches!(progress.status, 400 | 403 | 404 | 409 | 410)
                  || active.failures + 1 >= MAX_FAILURES
               {
                  achievement_fallback(
                     &active,
                     options.achievement_bypass,
                     &format!("heartbeat HTTP {}", progress.status),
                     run,
                  )
                  .await;
               } else {
                  fail(
                     active,
                     stamp,
                     &format!("heartbeat HTTP {}", progress.status),
                  );
               }
            },
            Err(err) => {
               if terminal {
                  store(beat_failed(&active, stamp, &err));
               } else if active.failures + 1 >= MAX_FAILURES {
                  achievement_fallback(&active, options.achievement_bypass, &err, run).await;
               } else {
                  fail(active, stamp, &err);
               }
            },
         }
      },
      quest::Kind::Game | quest::Kind::Stream | quest::Kind::Unsupported => {
         done(
            &active.id,
            "this task needs game presence, which this plugin cannot send",
            false,
         );
      },
   }
}

fn fail(active: Active, stamp: u64, reason: &str) {
   let mut next = active;
   next.failures += 1;
   next.next_due = stamp + 5_000 + jitter(5_000);
   next.note = reason.to_owned();
   if next.failures >= MAX_FAILURES {
      next.done = true;
      next.note = format!("giving up: {reason}");
   }
   store(next);
}

/// One quest's work for this tick.
type Job = Pin<Box<dyn Future<Output = ()>>>;

/// Awaits every queued job on the guest's executor, waking the whole batch
/// when any of them makes progress.
async fn join_all(mut jobs: Vec<Job>) {
   std::future::poll_fn(|context| {
      jobs.retain_mut(|job| job.as_mut().poll(context).is_pending());
      if jobs.is_empty() {
         Poll::Ready(())
      } else {
         Poll::Pending
      }
   })
   .await;
}

/// Upstream floors a lane's configured limit; Sunbird's settings take free
/// text, so clamp it to the upstream slider range as well.
#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   reason = "a finite setting is floored and clamped to a small lane cap"
)]
fn lane_limit(value: f64, cap: usize) -> usize {
   if value.is_finite() {
      (value.floor() as usize).clamp(1, cap)
   } else {
      1
   }
}

async fn tick(run: u64) {
   let stamp = now();
   if stamp.saturating_sub(LAST_SCAN.get()) >= SCAN_MS {
      if let Err(err) = refresh(run).await {
         log(Level::Warn, &format!("scan: {err}"));
         LAST_SCAN.set(stamp);
      }
      if generation() != run {
         return;
      }
   }
   claim_done(run, false, None).await;
   if generation() != run {
      return;
   }
   let options = Options::load();
   let video_limit = lane_limit(options.video_concurrency, MAX_VIDEO_CONCURRENCY);
   let game_limit = lane_limit(options.game_concurrency, MAX_GAME_CONCURRENCY);
   let mut jobs: Vec<Job> = Vec::new();
   ACTIVE.with_borrow_mut(|active_list| {
      // A quest holds its lane slot until it settles, as upstream's lanes do,
      // so the limit is the number of quests in flight, not the number of
      // writes one tick starts.
      let mut held_video = 0usize;
      let mut held_game = 0usize;
      for active in active_list.iter() {
         if active.done
            || !active.started
            || paused(&active.id)
            || (options.orb_quests_only && active.orb <= 0)
            || matches!(
               active.kind,
               quest::Kind::Game | quest::Kind::Stream | quest::Kind::Unsupported
            )
         {
            continue;
         }
         if active.kind == quest::Kind::Video {
            held_video += 1;
         } else {
            held_game += 1;
         }
      }
      let mut free_video = video_limit.saturating_sub(held_video);
      let mut free_game = game_limit.saturating_sub(held_game);
      for (index, active) in active_list.iter_mut().enumerate() {
         if active.done
            || active.next_due > stamp
            || paused(&active.id)
            || (options.orb_quests_only && active.orb <= 0)
            || matches!(
               active.kind,
               quest::Kind::Game | quest::Kind::Stream | quest::Kind::Unsupported
            )
         {
            continue;
         }
         if !active.started {
            let free = if active.kind == quest::Kind::Video {
               &mut free_video
            } else {
               &mut free_game
            };
            if *free == 0 {
               continue;
            }
            *free -= 1;
            active.started = true;
         }
         jobs.push(Box::pin(process(index, stamp, run)));
      }
   });
   join_all(jobs).await;
}

struct OrionQuests;

#[sunbird_sdk::plugin(
   tags: Hook,
   settings: Options,
   grants: [discord_write, http],
   description: "Completes Discord quests: enrolls them, advances video and activity progress, and claims rewards (OrionQuests port)",
   version: "0.1.0",
   author: "alunit3",
   platform: "desktop",
)]
impl Plugin for OrionQuests {
   async fn init() -> Result<(), String> {
      let command = declare(
         Hook::Command.into(),
         "orion",
         "Completes Discord quests",
         None,
         &[
            Parameter {
               name:        "action".to_owned(),
               description: "start, stop, status, preview, debug, claim, pause, or resume"
                  .to_owned(),
               kind:        ParameterKind::Text,
               required:    true,
            },
            Parameter {
               name:        "quest".to_owned(),
               description: "Quest id or part of its name, for claim, pause, and resume".to_owned(),
               kind:        ParameterKind::Text,
               required:    false,
            },
         ],
      )
      .map_err(|err| format!("{err:?}"))?;
      COMMAND.set(Some(command));
      match add_user_panel(None) {
         Ok(panel) => {
            PANEL.with_borrow_mut(|slot| *slot = Some(panel));
            log(Level::Info, "status panel ready");
         },
         Err(err) => {
            log(
               Level::Warn,
               &format!("no status panel on this build: {}", err.name()),
            )
         },
      }
      let options = Options::load();
      if options.auto_start {
         start();
      }
      // The loop is deferred once per session, so start and stop only flip
      // RUNNING and a reload is the way to replace a loop that trapped. Pending
      // OAuth cleanups also run at load, even with the engine stopped.
      defer(Hook::Tick.into(), 0);
      defer(Hook::Cleanup.into(), 0);
      Ok(())
   }

   async fn deferred(tag: Hook, _id: u64) {
      if tag == Hook::Cleanup {
         achievement::retry_pending().await;
         return;
      }
      if tag != Hook::Tick {
         return;
      }
      loop {
         sleep(1_000).await;
         if RUNNING.get() {
            tick(generation()).await;
         }
         draw_panel();
      }
   }

   /// Desktop keeps every account connected, so a switch sends no READY. Any
   /// queued or in-flight work belongs to the account that left.
   async fn account_switched(_user: u64) {
      reset_for_account();
      achievement::retry_pending().await;
   }

   async fn command_with(tag: Hook, arguments: Vec<Argument>, _place: Place) -> Outcome {
      if tag != Hook::Command {
         return Outcome::None;
      }
      let mut action = String::new();
      let mut target = String::new();
      for argument in arguments {
         match (argument.name.as_str(), argument.value) {
            ("action", CommandValue::Text(text)) => action = text,
            ("quest", CommandValue::Text(text)) => target = text,
            _ => {},
         }
      }
      match action.trim().to_lowercase().as_str() {
         "start" => {
            start();
            Outcome::Reply("OrionQuests started".to_owned())
         },
         "stop" => {
            stop();
            Outcome::Reply("OrionQuests stopped".to_owned())
         },
         "status" => Outcome::Reply(status_text()),
         "preview" => {
            if PANEL.with_borrow(Option::is_none) {
               return Outcome::Reply("Status card is unavailable on this build".to_owned());
            }
            PREVIEW_UNTIL.set(now() + 15_000);
            draw_panel();
            Outcome::Reply("Status card previewed for 15 seconds".to_owned())
         },
         "debug" => {
            match quest::snapshot().await {
               Ok(snapshot) => {
                  Outcome::Reply(format!(
                     "scanned {}, tasks {}, runnable {}, enrolled {}, claimed {}, orb {}\n{}",
                     snapshot.scanned,
                     snapshot.with_tasks,
                     snapshot.runnable,
                     snapshot.enrolled,
                     snapshot.claimed,
                     snapshot.orb_quests,
                     snapshot.sample.unwrap_or_else(|| "no sample".to_owned())
                  ))
               },
               Err(err) => Outcome::Reply(format!("debug: {err}")),
            }
         },
         "claim" => {
            let ids = if target.trim().is_empty() {
               None
            } else {
               let matches = resolve_quests(&target, true);
               if matches.is_empty() {
                  return Outcome::Reply(format!("No queued quest matches {}", target.trim()));
               }
               Some(matches.into_iter().map(|(id, _)| id).collect::<Vec<_>>())
            };
            let waiting = ACTIVE.with_borrow_mut(|active_list| {
               let mut count = 0;
               for active in active_list.iter_mut().filter(|active| {
                  active.done
                     && active.completed
                     && !active.claimed
                     && ids.as_ref().is_none_or(|ids| ids.contains(&active.id))
               }) {
                  active.claim_waiting = false;
                  active.claim_after = 0;
                  count += 1;
               }
               count
            });
            if waiting == 0 {
               return Outcome::Reply("No completed quest is waiting to be claimed".to_owned());
            }
            claim_done(generation(), true, ids).await;
            Outcome::Reply(format!(
               "Claiming {waiting} quest{}",
               if waiting == 1 { "" } else { "s" }
            ))
         },
         "pause" => {
            if target.trim().is_empty() {
               return Outcome::Reply("usage: /orion pause <quest>".to_owned());
            }
            let matches = resolve_quests(&target, false);
            if matches.is_empty() {
               return Outcome::Reply(format!("No queued quest matches {}", target.trim()));
            }
            let ids = matches.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
            PAUSED.with_borrow_mut(|paused| {
               for id in &ids {
                  if !paused.contains(id) {
                     paused.push(id.clone());
                  }
               }
            });
            ACTIVE.with_borrow_mut(|active_list| {
               for active in active_list {
                  if ids.contains(&active.id) {
                     active.started = false;
                  }
               }
            });
            draw_panel();
            let names = matches
               .iter()
               .map(|(_, name)| name.as_str())
               .collect::<Vec<_>>()
               .join(", ");
            Outcome::Reply(format!("Paused {names}"))
         },
         "resume" => {
            if target.trim().is_empty() {
               return Outcome::Reply("usage: /orion resume <quest>".to_owned());
            }
            let matches = resolve_quests(&target, false);
            if matches.is_empty() {
               return Outcome::Reply(format!("No queued quest matches {}", target.trim()));
            }
            let ids = matches.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
            PAUSED.with_borrow_mut(|paused| paused.retain(|id| !ids.contains(id)));
            draw_panel();
            let names = matches
               .iter()
               .map(|(_, name)| name.as_str())
               .collect::<Vec<_>>()
               .join(", ");
            Outcome::Reply(format!("Resumed {names}"))
         },
         _ => {
            Outcome::Reply(
               "usage: /orion start | stop | status | preview | debug | claim [quest] | pause \
                <quest> | resume <quest>"
                  .to_owned(),
            )
         },
      }
   }

   async fn ui_event(tag: Hook, event: ui_handler::Event, _place: Place) {
      if tag != Hook::Panel || !matches!(event, ui_handler::Event::Press) {
         return;
      }
      stop();
      toast("OrionQuests stopped");
   }

   /// The debug shell's `POST /plugins/orion-quests/press` reaches this; with
   /// `preview` it shows the card for 15 seconds without running a quest.
   async fn setting_pressed(key: String) {
      if key != "preview" {
         return;
      }
      PREVIEW_UNTIL.set(now() + 15_000);
      draw_panel();
   }
}
