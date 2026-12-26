//! Scheduled prompts are log entries. A tick and its next deadline commit
//! together, so multiple hosts can safely observe the same durable timer.
use super::{Append, Delivery, Engine, Error, Kind, ToolContext, agents, entries::sources};
use chrono::{DateTime, Datelike, Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
    time::Duration,
};
use syzygy_runtime_storage::{LogError, NewEntry, Query, Write};

const TIMER: &str = "schedule";
fn process_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

struct Cron([BTreeSet<u32>; 5]);
impl Cron {
    fn parse(expression: &str) -> Result<Self, Error> {
        let invalid = || Error::Invalid("Expected a five-field local-time cron expression.".into());
        let fields: Vec<_> = expression.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(invalid());
        }
        let mut sets: [BTreeSet<u32>; 5] = Default::default();
        for (i, (lo, hi)) in [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)]
            .into_iter()
            .enumerate()
        {
            let num = |s: &str| s.parse::<u32>().map_err(|_| invalid());
            for item in fields[i].split(',') {
                let (range, step) = item.split_once('/').unwrap_or((item, "1"));
                let step = num(step)?;
                let (start, end) = if range == "*" {
                    (lo, hi)
                } else if let Some((a, b)) = range.split_once('-') {
                    (num(a)?, num(b)?)
                } else {
                    (
                        num(range)?,
                        if item.contains('/') { hi } else { num(range)? },
                    )
                };
                if step == 0 || start < lo || end > hi || end < start {
                    return Err(invalid());
                }
                sets[i].extend(
                    (start..=end)
                        .step_by(step as usize)
                        .map(|n| if i == 4 { n % 7 } else { n }),
                );
            }
        }
        Ok(Self(sets))
    }
    fn next(&self, after: u64) -> Result<u64, Error> {
        let start = local(after)?.date_naive();
        let [minutes, hours, days, months, weekdays] = &self.0;
        for date in start.iter_days().take(366 * 8) {
            if !months.contains(&date.month()) {
                continue;
            }
            let day = days.contains(&date.day());
            let weekday = weekdays.contains(&date.weekday().num_days_from_sunday());
            let matches = if days.len() < 31 && weekdays.len() < 7 {
                day || weekday
            } else {
                day && weekday
            };
            if !matches {
                continue;
            }
            for &hour in hours {
                for &minute in minutes {
                    let Some(time) = date.and_hms_opt(hour, minute, 0) else {
                        continue;
                    };
                    if let Some(when) = Local.from_local_datetime(&time).earliest()
                        && let Ok(ms) = u64::try_from(when.timestamp_millis())
                        && ms > after
                    {
                        return Ok(ms);
                    }
                }
            }
        }
        Err(Error::Invalid(
            "Cron expression has no upcoming match.".into(),
        ))
    }
}

fn local(ms: u64) -> Result<DateTime<Local>, Error> {
    Local
        .timestamp_millis_opt(ms as i64)
        .single()
        .ok_or_else(|| Error::Invalid("invalid time".into()))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Schedule {
    pub id: String,
    pub cron: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery: Option<String>,
    pub recurring: bool,
    session: Option<String>,
    next: u64,
    expires: Option<u64>,
}
impl Schedule {
    pub fn durable(&self) -> bool {
        self.session.is_none()
    }
    pub fn next_local(&self) -> String {
        local(self.next)
            .map(|t| t.format("%b %-d %-I:%M%P").to_string())
            .unwrap_or_default()
    }
    pub fn describe(&self) -> String {
        let fields: Vec<_> = self.cron.split_whitespace().collect();
        if let [m, h, "*", "*", "*"] = fields.as_slice()
            && let (Ok(hour), Ok(minute)) = (h.parse(), m.parse())
            && let Some(time) = chrono::NaiveTime::from_hms_opt(hour, minute, 0)
        {
            return time.format("Every day at %-I:%M %p").to_string();
        }
        self.cron.clone()
    }
    fn entry(&self, tag: &str, cancelled: bool) -> NewEntry {
        NewEntry::new(
            format!("schedule:{}:{tag}", self.id),
            TIMER,
            json!({"schedule":self,"cancelled":cancelled}),
        )
    }
}

/// Host policy at admission. The engine persists the already-rendered input.
#[derive(Default)]
pub struct SchedulePolicy {
    pub maximum: Option<usize>,
    pub lifetime: Option<Duration>,
    pub render: Option<fn(&str, &str) -> String>,
}

impl ToolContext {
    pub fn schedule(
        &self,
        cron: &str,
        prompt: &str,
        recurring: bool,
        durable: bool,
        policy: SchedulePolicy,
    ) -> Result<(Schedule, Append), Error> {
        if self.kind != Kind::Chat || prompt.trim().is_empty() {
            return Err(Error::Invalid(
                "A scheduled prompt needs a chat and text.".into(),
            ));
        }
        if let Some(max) = policy.maximum
            && self.engine.schedules(&self.conversation)?.len() >= max
        {
            return Err(Error::Invalid(format!(
                "Maximum of {max} scheduled prompts."
            )));
        }
        let now = self.engine.now();
        let id =
            agents::derived("timer", &self.conversation, &self.idempotency_key)[6..14].to_string();
        let schedule = Schedule {
            delivery: policy.render.map(|render| render(&id, prompt)),
            id,
            cron: cron.into(),
            prompt: prompt.into(),
            recurring,
            session: (!durable).then(|| process_id().into()),
            next: Cron::parse(cron)?.next(now)?,
            expires: policy
                .lifetime
                .map(|d| now.saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))),
        };
        let append = Append {
            conversation: self.conversation.clone(),
            entries: vec![schedule.entry("start", false)],
        };
        Ok((schedule, append))
    }
    pub fn cancel_schedule(&self, id: &str) -> Result<Option<Append>, Error> {
        Ok(self
            .engine
            .schedules(&self.conversation)?
            .into_iter()
            .find(|s| s.id == id)
            .map(|s| Append {
                conversation: self.conversation.clone(),
                entries: vec![s.entry("delete", true)],
            }))
    }
}

impl Engine {
    fn active_schedules(
        &self,
        id: Option<&str>,
    ) -> Result<BTreeMap<(String, String), Schedule>, Error> {
        let query = match id {
            Some(id) => Query::conversation(self.workspace(), id),
            None => Query::workspace(self.workspace()),
        };
        let mut tasks = BTreeMap::new();
        let now = self.now();
        for entry in self.log().read(&query.kinds(&[TIMER]))? {
            let task: Schedule = serde_json::from_value(entry.body["schedule"].clone())
                .map_err(|e| Error::Invalid(e.to_string()))?;
            let key = (entry.conversation, task.id.clone());
            if entry.body["cancelled"] == true
                || task.expires.is_some_and(|at| at <= now)
                || task.session.as_deref().is_some_and(|s| s != process_id())
            {
                tasks.remove(&key);
            } else {
                tasks.insert(key, task);
            }
        }
        Ok(tasks)
    }
    pub fn schedules(&self, id: &str) -> Result<Vec<Schedule>, Error> {
        Ok(self.active_schedules(Some(id))?.into_values().collect())
    }
    /// Missed runs coalesce to one prompt. Never deliver as operator input.
    pub fn tick_schedules(&self) -> Result<(), Error> {
        let now = self.now();
        for ((id, _), mut task) in self.active_schedules(None)? {
            if task.next > now {
                continue;
            }
            let Some(last) = self
                .log()
                .read(
                    &Query::conversation(self.workspace(), &id)
                        .newest_first()
                        .limit(1),
                )?
                .pop()
            else {
                continue;
            };
            if !self
                .schedules(&id)?
                .iter()
                .any(|s| s.id == task.id && s.next == task.next)
            {
                continue;
            }
            let key = format!("tick-{}-{}", task.id, task.next);
            let message = agents::incoming(
                &key,
                task.delivery.as_deref().unwrap_or(&task.prompt),
                sources::TOOL,
            )?;
            let mut append = Append::delivery(&id, &Delivery::new(message, sources::TOOL))?;
            if task.recurring {
                task.next = Cron::parse(&task.cron)?.next(now)?;
            }
            append.entries.push(task.entry(&key, !task.recurring));
            let write = Write {
                conversation: &id,
                after: Some(last.position),
                entries: &append.entries,
            };
            match self.log().append(self.workspace(), &[write]) {
                Ok(_) | Err(LogError::Stale) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    /// One clock per app host. It holds no conversation, credential or
    /// transport and stops when the host drops its engine.
    pub fn start_scheduler(&self) {
        let engine = Arc::downgrade(&self.0);
        std::thread::spawn(move || {
            while let Some(inner) = engine.upgrade() {
                let engine = Engine(inner);
                if let Err(error) = engine.tick_schedules() {
                    eprintln!("Scheduled input failed: {error}")
                }
                let delay = 60_000 - engine.now() % 60_000;
                drop(engine);
                std::thread::sleep(Duration::from_millis(delay));
            }
        });
    }
}

#[test]
fn cron_respects_steps_lists_ranges_and_invalid_dates() {
    let ms = |h, m| {
        Local
            .with_ymd_and_hms(2026, 12, 21, h, m, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64
    };
    assert_eq!(
        Cron::parse("*/15 8,10 * * 1-5")
            .unwrap()
            .next(ms(8, 45))
            .unwrap(),
        ms(10, 0)
    );
    assert!(Cron::parse("0 10 31 2 *").unwrap().next(ms(8, 0)).is_err());
    for bad in ["* *", "*/0 * * * *", "60 * * * *", "* * * * 9"] {
        assert!(Cron::parse(bad).is_err());
    }
}
