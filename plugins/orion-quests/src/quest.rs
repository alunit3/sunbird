//! `/quests/@me` parsing and the quest REST calls, shaped after
//! docs.discord.food/resources/quests and the upstream OrionQuests engine.

use std::cell::RefCell;

use crate::{
   sunbird::plugin::{
      discord::{
         Response,
         get,
      },
      discord_write::WriteMethod,
      host::current_user,
      json::{
         Kind as JsonKind,
         Value,
      },
   },
   traffic::{
      Guard,
      send_json,
      send_once,
   },
};

thread_local! {
   /// The first quest's config shape from the last fetch. A scan that queues
   /// nothing logs it, so the live payload can be compared with the parser.
   static FIRST_CONFIG: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// One line describing a config's keys and task map, using the same host JSON
/// calls the parser does.
fn sample_config(name: &str, config: Option<&Value>) -> String {
   let Some(config) = config else {
      return format!("{name}: no config");
   };
   let keys = config
      .entries()
      .into_iter()
      .map(|(key, _)| key)
      .collect::<Vec<_>>()
      .join(",");
   let tasks = either(config, "task_config_v2", "taskConfigV2")
      .and_then(|task_config| task_config.get("tasks"))
      .map(|tasks| {
         tasks
            .entries()
            .into_iter()
            .map(|(key, task)| {
               format!(
                  "{key}:{}",
                  task
                     .get("target")
                     .and_then(|target| target.integer())
                     .unwrap_or(-1)
               )
            })
            .collect::<Vec<_>>()
            .join(",")
      })
      .unwrap_or_else(|| "missing".to_owned());
   format!("{name} | config keys=[{keys}] | tasks=[{tasks}]")
}

/// The first quest's config shape from the last fetch, for diagnostics.
#[must_use]
pub fn first_config() -> Option<String> {
   FIRST_CONFIG.with_borrow(Clone::clone)
}

/// One task a quest asks for.
#[derive(Clone, Debug)]
pub struct Task {
   pub key:    String,
   pub target: i64,
   pub app_id: Option<String>,
   pub kind:   Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
   Video,
   Activity,
   Achievement,
   Game,
   Stream,
   Unsupported,
}

/// A quest from `GET /quests/@me`, flattened to what the engine needs.
#[derive(Clone, Debug)]
pub struct Quest {
   pub id:        String,
   pub name:      String,
   pub app_id:    Option<String>,
   pub enrolled:  bool,
   pub completed: bool,
   pub claimed:   bool,
   pub orb:       i64,
   /// Every task key and target in `config.task_config_v2.tasks`.
   pub tasks:     Vec<(String, i64)>,
   /// `user_status.progress[key].value` for every task the server reports.
   pub progress:  Vec<(String, i64)>,
   /// `traffic_metadata_sealed`, echoed back on enroll and claim.
   pub sealed:    Option<String>,
}

/// What a task write credited.
#[derive(Clone, Debug)]
pub struct Progress {
   pub value:     Option<i64>,
   pub completed: bool,
   pub status:    u16,
}

#[derive(Clone, Debug)]
pub struct Claim {
   pub claimed: bool,
   pub captcha: bool,
   pub message: Option<String>,
   pub status:  u16,
}

/// Keys upstream refuses to automate: consoles, and the in-game achievement
/// tracker. They have to be filtered before the generic `PLAY` rule, since
/// `PLAY_ON_XBOX` and `PLAY_ON_PLAYSTATION` also start with `PLAY`.
const BLOCKED: [&str; 3] = ["PLAY_ON_XBOX", "PLAY_ON_PLAYSTATION", "ACHIEVEMENT_IN_GAME"];

fn non_null(value: &Value) -> bool {
   !matches!(value.kind(), JsonKind::Null)
}

/// The snake_case field, else Discord's occasional camelCase spelling. A null
/// snake_case value counts as absent so the camelCase copy can still be read.
fn either(value: &Value, snake: &str, camel: &str) -> Option<Value> {
   match value.get(snake) {
      Some(found) if non_null(&found) => Some(found),
      _ => value.get(camel),
   }
}

/// A snowflake that arrives as either a JSON string or a number.
fn id_text(value: &Value) -> Option<String> {
   value
      .text()
      .or_else(|| value.integer().map(|id| id.to_string()))
}

fn quantity(value: &Value, snake: &str, camel: &str) -> i64 {
   either(value, snake, camel)
      .and_then(|quantity| quantity.integer())
      .unwrap_or(0)
}

fn parse_quest(value: &Value) -> Option<Quest> {
   let id = value.get("id").and_then(|id| id_text(&id))?;
   let config = value.get("config");
   let messages = config.as_ref().and_then(|config| config.get("messages"));
   let name = messages
      .as_ref()
      .and_then(|messages| either(messages, "quest_name", "questName"))
      .and_then(|name| name.text())
      .filter(|name| !name.is_empty())
      .or_else(|| {
         config
            .as_ref()
            .and_then(|config| config.get("application"))
            .and_then(|application| application.get("name"))
            .and_then(|name| name.text())
            .filter(|name| !name.is_empty())
      })
      .unwrap_or_else(|| id.clone());
   FIRST_CONFIG.with_borrow_mut(|sample| {
      if sample.is_none() {
         *sample = Some(sample_config(&name, config.as_ref()));
      }
   });
   let app_id = config
      .as_ref()
      .and_then(|config| config.get("application"))
      .and_then(|application| application.get("id"))
      .and_then(|id| id_text(&id))
      .or_else(|| {
         config
            .as_ref()
            .and_then(|config| either(config, "task_config_v2", "taskConfigV2"))
            .and_then(|task_config| task_config.get("tasks"))
            .and_then(|tasks| {
               tasks.entries().into_iter().find_map(|(_, task)| {
                  let applications = task.get("applications")?.items();
                  let application = applications.first()?;
                  application.get("id").and_then(|id| id_text(&id))
               })
            })
      });
   let status = either(value, "user_status", "userStatus");
   let enrolled = status.as_ref().is_some_and(|status| {
      either(status, "enrolled_at", "enrolledAt").is_some_and(|at| non_null(&at))
   });
   let completed = status.as_ref().is_some_and(|status| {
      either(status, "completed_at", "completedAt").is_some_and(|at| non_null(&at))
   });
   let claimed = status.as_ref().is_some_and(|status| {
      either(status, "claimed_at", "claimedAt").is_some_and(|at| non_null(&at))
   });
   let orb = config
      .as_ref()
      .and_then(|config| either(config, "rewards_config", "rewardsConfig"))
      .and_then(|rewards| rewards.get("rewards"))
      .map(|rewards| rewards.items())
      .unwrap_or_default()
      .iter()
      .map(|reward| {
         quantity(reward, "orb_quantity", "orbQuantity")
            + quantity(reward, "premium_orb_quantity", "premiumOrbQuantity")
      })
      .sum::<i64>();
   let tasks: Vec<(String, i64)> = config
      .as_ref()
      .and_then(|config| either(config, "task_config_v2", "taskConfigV2"))
      .and_then(|task_config| task_config.get("tasks"))
      .map(|tasks| {
         tasks
            .entries()
            .into_iter()
            .filter_map(|(key, task)| {
               let target = task
                  .get("target")
                  .and_then(|target| target.integer())
                  .unwrap_or(0);
               (target > 0).then_some((key, target))
            })
            .collect()
      })
      .unwrap_or_default();
   let progress: Vec<(String, i64)> = status
      .as_ref()
      .and_then(|status| status.get("progress"))
      .map(|progress| {
         progress
            .entries()
            .into_iter()
            .filter_map(|(key, task)| {
               task
                  .get("value")
                  .and_then(|value| value.integer())
                  .map(|value| (key, value))
            })
            .collect()
      })
      .unwrap_or_default();
   let sealed = either(value, "traffic_metadata_sealed", "trafficMetadataSealed")
      .and_then(|sealed| sealed.text());
   Some(Quest {
      id,
      name,
      app_id,
      enrolled,
      completed,
      claimed,
      orb,
      tasks,
      progress,
      sealed,
   })
}

/// What one read-only pass over `/quests/@me` saw, without enrolling anything.
pub struct Snapshot {
   pub scanned:    usize,
   pub with_tasks: usize,
   pub runnable:   usize,
   pub enrolled:   usize,
   pub claimed:    usize,
   pub orb_quests: usize,
   pub sample:     Option<String>,
}

async fn list() -> Result<Vec<Quest>, String> {
   let response = get("/quests/@me".to_owned()).await?;
   if !(200..300).contains(&response.status) {
      return Err(format!("GET /quests/@me returned HTTP {}", response.status));
   }
   let root = Value::parse(&response.body)
      .ok_or_else(|| "GET /quests/@me returned a body that is not JSON".to_owned())?;
   FIRST_CONFIG.with_borrow_mut(|sample| *sample = None);
   // `{ "quests": [...] }` is the documented shape; a bare array is accepted
   // in case the endpoint is ever served that way. Any other shape is an
   // error: treating it as empty would drop every queued quest.
   let items = match root.get("quests") {
      Some(quests) if quests.kind() == JsonKind::Array => quests.items(),
      Some(_) => {
         return Err("GET /quests/@me returned a non-array quests field".to_owned());
      },
      None if root.kind() == JsonKind::Array => root.items(),
      None => return Err("GET /quests/@me returned no quest list".to_owned()),
   };
   Ok(items.iter().filter_map(parse_quest).collect())
}

/// Reads the signed-in user's quests.
pub async fn fetch() -> Result<Vec<Quest>, String> {
   list().await
}

/// A read-only summary of the current quest list, for `/orion debug`.
pub async fn snapshot() -> Result<Snapshot, String> {
   let quests = list().await?;
   Ok(Snapshot {
      scanned:    quests.len(),
      with_tasks: quests
         .iter()
         .filter(|quest| !quest.tasks.is_empty())
         .count(),
      runnable:   quests.iter().filter(|quest| pick(quest).is_some()).count(),
      enrolled:   quests.iter().filter(|quest| quest.enrolled).count(),
      claimed:    quests.iter().filter(|quest| quest.claimed).count(),
      orb_quests: quests.iter().filter(|quest| quest.orb > 0).count(),
      sample:     first_config(),
   })
}

fn blocked(key: &str) -> bool {
   BLOCKED.contains(&key)
}

fn candidate(
   tasks: &[(String, i64)],
   accepts: impl Fn(&str) -> bool,
   kind: Kind,
) -> Option<(String, i64, Kind)> {
   tasks
      .iter()
      .find(|(key, _)| accepts(key))
      .map(|(key, target)| (key.clone(), *target, kind))
}

/// The task the engine should run, in upstream's priority order.
pub fn pick(quest: &Quest) -> Option<Task> {
   let tasks = quest
      .tasks
      .iter()
      .filter(|(key, target)| !blocked(key) && *target > 0)
      .cloned()
      .collect::<Vec<_>>();
   let (key, target, kind) = candidate(
      &tasks,
      |key| key == "ACHIEVEMENT_IN_ACTIVITY",
      Kind::Achievement,
   )
   .or_else(|| candidate(&tasks, |key| key == "PLAY_ACTIVITY", Kind::Activity))
   .or_else(|| candidate(&tasks, |key| key == "WATCH_VIDEO", Kind::Video))
   .or_else(|| candidate(&tasks, |key| key == "WATCH_VIDEO_ON_MOBILE", Kind::Video))
   .or_else(|| candidate(&tasks, |key| key.contains("VIDEO"), Kind::Video))
   .or_else(|| candidate(&tasks, |key| key == "PLAY_ON_DESKTOP", Kind::Game))
   .or_else(|| candidate(&tasks, |key| key.starts_with("PLAY"), Kind::Game))
   .or_else(|| candidate(&tasks, |key| key.starts_with("STREAM"), Kind::Stream))
   .or_else(|| candidate(&tasks, |key| key.contains("ACTIVITY"), Kind::Activity))
   .or_else(|| {
      quest
         .tasks
         .iter()
         .find(|(key, _)| blocked(key))
         .map(|(key, target)| (key.clone(), *target, Kind::Unsupported))
   })?;
   // The flattened `Quest` only carries the config application id, so a task's
   // own `applications[0].id` is not available here; upstream's values match it
   // in practice.
   Some(Task {
      key,
      target,
      app_id: quest.app_id.clone(),
      kind,
   })
}

/// A JSON string for `sealed`, or `null` when there is none.
fn sealed_json(sealed: Option<&str>) -> String {
   sealed.map_or_else(|| "null".to_owned(), quoted)
}

/// JSON-escapes `"`, `\` and control characters, then wraps the text in quotes.
pub(crate) fn quoted(text: &str) -> String {
   let mut out = String::with_capacity(text.len() + 2);
   out.push('"');
   for ch in text.chars() {
      match ch {
         '"' => out.push_str("\\\""),
         '\\' => out.push_str("\\\\"),
         '\u{08}' => out.push_str("\\b"),
         '\u{0c}' => out.push_str("\\f"),
         '\n' => out.push_str("\\n"),
         '\r' => out.push_str("\\r"),
         '\t' => out.push_str("\\t"),
         ch if (ch as u32) < 0x20 => {
            out.push_str(&format!("\\u{:04x}", ch as u32));
         },
         ch => out.push(ch),
      }
   }
   out.push('"');
   out
}

/// Accepts `quest`; the response is what the caller classifies. Enrollment
/// uses one try so a rate limit never stalls the scan, and the caller sets a
/// cooldown from Discord's `retry_after`. With `verbose`, each phase is logged.
pub async fn enroll(quest: &Quest, verbose: bool, run: u64) -> Result<Response, String> {
   let body = format!(
      concat!(
         "{{\"location\":11,\"is_targeted\":false,\"metadata_sealed\":null,",
         "\"traffic_metadata_sealed\":{}}}"
      ),
      sealed_json(quest.sealed.as_deref())
   );
   if verbose {
      crate::log_info(&format!(
         "enroll {}: sending {} bytes",
         quest.name,
         body.len()
      ));
   }
   let response = send_once(
      WriteMethod::Post,
      &format!("/quests/{}/enroll", quest.id),
      Some(body),
      Guard::run(run),
   )
   .await?;
   if verbose {
      crate::log_info(&format!("enroll {}: HTTP {}", quest.name, response.status));
   }
   Ok(response)
}

fn progress_value(body: &Value, key: &str, fallbacks: &[&str]) -> Option<i64> {
   let progress = body.get("progress")?;
   std::iter::once(key)
      .chain(fallbacks.iter().copied())
      .find_map(|name| {
         progress
            .get(name)
            .and_then(|task| task.get("value"))
            .and_then(|value| value.integer())
      })
}

fn completed_at(body: &Value) -> bool {
   body
      .get("completed_at")
      .or_else(|| body.get("completedAt"))
      .is_some_and(|at| non_null(&at))
}

fn parse_progress(response: &Response, key: &str, fallbacks: &[&str]) -> Progress {
   let body = Value::parse(&response.body);
   let value = body
      .as_ref()
      .and_then(|body| progress_value(body, key, fallbacks));
   let completed = body.as_ref().is_some_and(completed_at);
   Progress {
      value,
      completed,
      status: response.status,
   }
}

/// Posts video progress. `timestamp` is seconds into the video.
pub async fn video(id: &str, key: &str, timestamp: f64, run: u64) -> Result<Progress, String> {
   let body = format!("{{\"timestamp\":{timestamp:.6}}}");
   let response = send_json(
      WriteMethod::Post,
      &format!("/quests/{id}/video-progress"),
      Some(body),
      Guard::run(run),
   )
   .await?;
   Ok(parse_progress(&response, key, &[
      "WATCH_VIDEO",
      "WATCH_VIDEO_ON_MOBILE",
   ]))
}

/// Posts one activity or achievement heartbeat.
pub async fn heartbeat(
   id: &str,
   key: &str,
   stream_key: &str,
   app_id: Option<&str>,
   terminal: bool,
   run: u64,
) -> Result<Progress, String> {
   let body = format!(
      "{{\"stream_key\":{},\"application_id\":{},\"terminal\":{terminal}}}",
      quoted(stream_key),
      quoted(app_id.unwrap_or(""))
   );
   let response = send_json(
      WriteMethod::Post,
      &format!("/quests/{id}/heartbeat"),
      Some(body),
      Guard::run(run),
   )
   .await?;
   Ok(parse_progress(&response, key, &[
      "PLAY_ACTIVITY",
      "ACHIEVEMENT_IN_ACTIVITY",
   ]))
}

fn parse_claim(response: &Response) -> Claim {
   let Some(body) = Value::parse(&response.body) else {
      return Claim {
         claimed: false,
         captcha: false,
         message: None,
         status:  response.status,
      };
   };
   let claimed = body
      .get("claimed_at")
      .or_else(|| body.get("claimedAt"))
      .is_some_and(|at| non_null(&at));
   let captcha = [
      "captcha_key",
      "captcha_sitekey",
      "captchaKey",
      "captchaSitekey",
   ]
   .iter()
   .any(|key| body.get(key).is_some_and(|value| non_null(&value)));
   let message = body.get("message").and_then(|message| message.text());
   Claim {
      claimed,
      captcha,
      message,
      status: response.status,
   }
}

/// Claims the reward.
pub async fn claim(quest: &Quest, run: u64) -> Result<Claim, String> {
   let body = format!(
      "{{\"platform\":0,\"location\":11,\"is_targeted\":false,\"metadata_sealed\":null,\"\
       traffic_metadata_sealed\":{}}}",
      sealed_json(quest.sealed.as_deref())
   );
   let response = send_json(
      WriteMethod::Post,
      &format!("/quests/{}/claim-reward", quest.id),
      Some(body),
      Guard::run(run),
   )
   .await?;
   Ok(parse_claim(&response))
}

fn channel_id(channels: &[Value], wanted: i64) -> Option<String> {
   channels
      .iter()
      .find(|channel| channel.get("type").and_then(|kind| kind.integer()) == Some(wanted))
      .and_then(|channel| channel.get("id").and_then(|id| id_text(&id)))
}

/// A stream key for heartbeats: the first DM channel, else the first voice
/// channel of the first guild.
pub async fn stream_key() -> Result<String, String> {
   let Some(me) = current_user() else {
      return Err("no signed-in user to build a stream key for".to_owned());
   };
   let response = get("/users/@me/channels".to_owned()).await?;
   if !(200..300).contains(&response.status) {
      return Err(format!(
         "GET /users/@me/channels returned HTTP {}",
         response.status
      ));
   }
   let channels = Value::parse(&response.body)
      .ok_or_else(|| "GET /users/@me/channels returned a body that is not JSON".to_owned())?;
   if let Some(id) = channel_id(&channels.items(), 1) {
      return Ok(format!("call:{id}:{me}"));
   }
   let response = get("/users/@me/guilds".to_owned()).await?;
   if !(200..300).contains(&response.status) {
      return Err(format!(
         "GET /users/@me/guilds returned HTTP {}",
         response.status
      ));
   }
   let guilds = Value::parse(&response.body)
      .ok_or_else(|| "GET /users/@me/guilds returned a body that is not JSON".to_owned())?;
   for guild in guilds
      .items()
      .into_iter()
      .filter_map(|guild| guild.get("id").and_then(|id| id_text(&id)))
      .take(20)
   {
      let response = get(format!("/guilds/{guild}/channels")).await?;
      if !(200..300).contains(&response.status) {
         continue;
      }
      let Some(channels) = Value::parse(&response.body) else {
         continue;
      };
      if let Some(id) = channel_id(&channels.items(), 2) {
         return Ok(format!("guild:{guild}:{id}:{me}"));
      }
   }
   Err("no DM or voice channel to build a stream key from".to_owned())
}
