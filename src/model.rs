use std::collections::{BTreeMap, BTreeSet};

use chrono::{NaiveDate, NaiveTime};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_PEOPLE: usize = 12;
pub const MAX_VIDEOS: usize = 100;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct State {
    pub people: BTreeMap<String, Person>,
    pub videos: BTreeSet<String>,
    pub day_videos: BTreeMap<NaiveDate, String>,
    pub schedule: Option<NaiveTime>,
    pub cookies: Vec<Value>,
    pub profile_initialized: bool,
    pub profile_ready: bool,
    pub login_requested: bool,
    pub auth: Option<crate::auth::Grant>,
    pub check_requested: bool,
    pub test_requested: Option<TestRequest>,
    pub lease_until: i64,
    pub warned_day: Option<NaiveDate>,
    pub last_updates: BTreeMap<i64, i64>,
}

#[derive(Deserialize, Serialize)]
pub struct TestRequest {
    pub handle: String,
    pub expires_at: i64,
    #[serde(default)]
    pub video: Option<VideoTest>,
}

#[derive(Deserialize, Serialize)]
pub enum VideoTest {
    FromFeed,
    Exact(String),
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Person {
    pub selected: bool,
    pub archived: bool,
    pub attempts: BTreeMap<NaiveDate, Delivery>,
    pub streak: Option<Observation>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Delivery {
    PreflightFailed,
    Unconfirmed,
    Sent,
}

#[derive(Deserialize, Serialize)]
pub struct Observation {
    pub timestamp: i64,
    pub streak: Streak,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub enum Streak {
    Days(u32),
    Absent,
    Unavailable,
}

impl State {
    pub fn claim(&mut self, name: &str, day: NaiveDate, status: Delivery) -> bool {
        if self.schedule.is_none() {
            return false;
        }
        let Some(person) = self
            .people
            .get_mut(name)
            .filter(|person| person.selected && !person.archived)
        else {
            return false;
        };
        let std::collections::btree_map::Entry::Vacant(attempt) = person.attempts.entry(day) else {
            return false;
        };
        attempt.insert(status);
        true
    }
}

impl Person {
    pub fn bot_days(&self, mut day: NaiveDate) -> usize {
        if self.attempts.get(&day) != Some(&Delivery::Sent) {
            day = day.pred_opt().unwrap_or(day);
        }
        let mut days = 0;
        while self.attempts.get(&day) == Some(&Delivery::Sent) {
            days += 1;
            let Some(previous) = day.pred_opt() else {
                break;
            };
            day = previous;
        }
        days
    }
}

pub fn username(input: &str) -> Option<String> {
    let name = input.strip_prefix('@').unwrap_or(input);
    (name.len() <= 24
        && !name.is_empty()
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.')))
    .then(|| name.to_ascii_lowercase())
}

pub fn tiktok_url(url: &Url) -> bool {
    url.scheme() == "https"
        && matches!(url.host_str(), Some("www.tiktok.com" | "tiktok.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

pub fn video_url(input: &str) -> Option<String> {
    let url = Url::parse(input).ok()?;
    if !tiktok_url(&url) {
        return None;
    }
    let parts: Vec<_> = url.path_segments()?.collect();
    let [profile, "video", id] = parts.as_slice() else {
        return None;
    };
    let name = username(profile.strip_prefix('@')?)?;
    (!id.is_empty() && id.len() <= 30 && id.bytes().all(|c| c.is_ascii_digit()))
        .then(|| format!("https://www.tiktok.com/@{name}/video/{id}"))
}

pub fn short_video_url(input: &str) -> Option<Url> {
    let url = Url::parse(input).ok()?;
    (url.scheme() == "https"
        && matches!(url.host_str(), Some("vt.tiktok.com" | "vm.tiktok.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

pub fn delivery_window(now: NaiveTime, scheduled: NaiveTime) -> bool {
    let lag = now.signed_duration_since(scheduled).num_seconds();
    (0..15 * 60).contains(&lag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tiktok_short_hosts_can_be_resolved() {
        assert!(short_video_url("https://vt.tiktok.com/abc/").is_some());
        assert!(short_video_url("https://vm.tiktok.com/abc/").is_some());
        assert!(short_video_url("https://vt.tiktok.com.example.com/abc").is_none());
        assert!(short_video_url("https://vt.tiktok.com@127.0.0.1/").is_none());
        assert!(short_video_url("http://vt.tiktok.com/abc").is_none());
    }

    #[test]
    fn recipient_can_only_claim_one_attempt_per_day() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let mut state = State {
            schedule: NaiveTime::from_hms_opt(21, 0, 0),
            ..State::default()
        };
        for name in ["friend", "another"] {
            state.people.insert(
                name.into(),
                Person {
                    selected: true,
                    ..Person::default()
                },
            );
        }
        assert!(state.claim("friend", day, Delivery::Unconfirmed));
        assert!(!state.claim("friend", day, Delivery::Unconfirmed));
        assert!(state.claim("another", day, Delivery::Unconfirmed));
        state.people.get_mut("friend").unwrap().archived = true;
        assert!(!state.claim("friend", day.succ_opt().unwrap(), Delivery::Unconfirmed));
        state.people.get_mut("friend").unwrap().archived = false;
        assert!(!state.claim("friend", day, Delivery::Unconfirmed));
        state.schedule = None;
        assert!(!state.claim("friend", day.succ_opt().unwrap(), Delivery::Unconfirmed));
    }

    #[test]
    fn unverified_delivery_does_not_increment_the_bot_streak() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let yesterday = day.pred_opt().unwrap();
        let mut person = Person::default();
        person
            .attempts
            .insert(yesterday.pred_opt().unwrap(), Delivery::Sent);
        person.attempts.insert(yesterday, Delivery::Sent);
        person.attempts.insert(day, Delivery::Unconfirmed);
        assert_eq!(person.bot_days(day), 2);
        assert_eq!(person.bot_days(day.succ_opt().unwrap()), 0);
        person.attempts.insert(day, Delivery::Sent);
        assert_eq!(person.bot_days(day), 3);
    }

    #[test]
    fn only_full_tiktok_video_links_are_accepted() {
        let valid = "https://www.tiktok.com/@author/video/123";
        assert_eq!(
            video_url("https://tiktok.com/@Author/video/123?a=1#x").as_deref(),
            Some(valid)
        );
        for url in [
            "https://www.tiktok.com.example.com/@author/video/123",
            "https://www.tiktok.com@evil.example/@author/video/123",
            "https://www.tiktok.com:8001/@author/video/123",
            "http://www.tiktok.com/@author/video/123",
            "https://www.tiktok.com/@author/photo/123",
            "https://www.tiktok.com/@author/video/12%2f3",
        ] {
            assert_eq!(video_url(url), None);
        }
    }
}
