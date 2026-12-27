//! The usage of every configured account side by side.
//!
//! The numbers come from each folder's captured `rate_limits.json`, so an account
//! nobody uses shows its last capture together with that capture's age. Only the
//! active account shows newer ones: those the bar has already fetched for it.
//! Folders signed in to the same login share one limit and are merged into one row.

use crate::api::{read_capture, ApiUsage};
use crate::compute::format_duration;
use crate::login::LoginId;
use chrono::{DateTime, Duration, Utc};
use std::path::{Path, PathBuf};

/// A configured Claude folder.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountFolder {
    pub name: String,
    pub path: PathBuf,
}

/// One rate-limit window that is still running.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageWindow {
    /// 0.0..=1.0.
    pub percent: f64,
    /// Time left, e.g. "3D 4H"; empty if the capture has no reset time.
    pub reset_in: String,
}

/// One login's usage: a row of the bar.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsage {
    /// Name of the active folder if it is in this row, else of the first one.
    pub name: String,
    /// How many configured folders share this login.
    pub folders: usize,
    pub active: bool,
    /// The folder a click switches to: the first one, or the next one of a row
    /// that is already active.
    pub select: usize,
    /// `None` when unknown, or when the window has ended since the capture.
    pub weekly: Option<UsageWindow>,
    pub hourly: Option<UsageWindow>,
    /// Age of the capture, e.g. "9H OLD"; empty below one hour.
    pub age: String,
}

/// Reads every folder's capture and merges the folders that share a login.
/// `logins[i]` belongs to `folders[i]`. `live` holds fetched numbers and the folder
/// they were fetched for; the active row shows them if that folder is in it.
pub fn read_accounts(
    folders: &[AccountFolder],
    logins: &[Option<LoginId>],
    active: usize,
    live: Option<(&Path, &ApiUsage)>,
    now: DateTime<Utc>,
) -> Vec<AccountUsage> {
    let has_window = |u: &ApiUsage| {
        window(u.weekly_percent, u.reset_at, now).is_some()
            || window(u.hourly_percent, u.hourly_reset_at, now).is_some()
    };
    group_folders(folders, logins)
        .into_iter()
        .map(|members| {
            let at = members.iter().position(|&i| i == active);
            // A newer capture without a running window must not hide an older one
            // that has numbers to show.
            let newest = || {
                members
                    .iter()
                    .filter_map(|&i| read_capture(&folders[i].path))
                    .max_by_key(|c| (has_window(&c.usage), c.captured_at))
            };
            let live = live.filter(|(path, _)| {
                at.is_some() && members.iter().any(|&i| folders[i].path == *path)
            });
            let (usage, captured_at) = match live {
                Some((_, live)) => (live.clone(), None),
                None => newest()
                    .map_or((ApiUsage::unavailable(), None), |c| (c.usage, c.captured_at)),
            };
            AccountUsage {
                name: folders[at.map_or(members[0], |p| members[p])].name.clone(),
                folders: members.len(),
                active: at.is_some(),
                select: at.map_or(members[0], |p| members[(p + 1) % members.len()]),
                weekly: window(usage.weekly_percent, usage.reset_at, now),
                hourly: window(usage.hourly_percent, usage.hourly_reset_at, now),
                age: captured_at.map_or_else(String::new, |t| age_label(now - t)),
            }
        })
        .collect()
}

/// Groups folder indexes by login, in configured order. An unknown login never
/// matches another one; the same path twice always does.
fn group_folders(folders: &[AccountFolder], logins: &[Option<LoginId>]) -> Vec<Vec<usize>> {
    let login = |i: usize| logins.get(i).and_then(Option::as_ref);
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for i in 0..folders.len() {
        let same = |&j: &usize| {
            folders[i].path == folders[j].path || login(i).is_some_and(|id| login(j) == Some(id))
        };
        match groups.iter_mut().find(|g| g.iter().any(same)) {
            Some(g) => g.push(i),
            None => groups.push(vec![i]),
        }
    }
    groups
}

fn window(percent: f64, reset_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<UsageWindow> {
    if percent < 0.0 || reset_at.is_some_and(|r| r <= now) {
        return None;
    }
    Some(UsageWindow {
        percent,
        reset_in: reset_at.map_or_else(String::new, |r| format_duration(r - now)),
    })
}

fn age_label(age: Duration) -> String {
    match age.num_hours() {
        i64::MIN..=0 => String::new(),
        h @ 1..=23 => format!("{h}H OLD"),
        h => format!("{}D OLD", h / 24),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 31, 12, 0, 0).unwrap()
    }

    /// A folder with a capture `age` old: `weekly` percent with 3 days left at
    /// `now`, and a 5-hour window at 72% that opened with the capture.
    fn folder(dir: &Path, name: &str, age: Duration, weekly: f64) -> AccountFolder {
        let path = dir.join(name);
        std::fs::create_dir_all(&path).unwrap();
        let captured = now() - age;
        let json = format!(
            r#"{{"captured_at":{},"rate_limits":{{"seven_day":{{"used_percentage":{weekly},"resets_at":{}}},"five_hour":{{"used_percentage":72,"resets_at":{}}}}}}}"#,
            captured.timestamp_millis(),
            (now() + Duration::days(3)).timestamp(),
            (captured + Duration::hours(5)).timestamp(),
        );
        std::fs::write(path.join("rate_limits.json"), json).unwrap();
        AccountFolder { name: name.into(), path }
    }

    #[test]
    fn fresh_capture_shows_both_windows_and_no_age() {
        let dir = TestDir::new();
        let f = [folder(dir.path(), "work", Duration::minutes(10), 40.0)];
        assert_eq!(
            read_accounts(&f, &[None], 0, None, now()),
            vec![AccountUsage {
                name: "work".into(),
                folders: 1,
                active: true,
                select: 0,
                weekly: Some(UsageWindow { percent: 0.4, reset_in: "3D 0H".into() }),
                hourly: Some(UsageWindow { percent: 0.72, reset_in: "4H 50M".into() }),
                age: String::new(),
            }]
        );
    }

    #[test]
    fn old_capture_drops_the_ended_window_and_tells_its_age() {
        let dir = TestDir::new();
        let f = [folder(dir.path(), "spare", Duration::hours(9), 40.0)];
        let row = read_accounts(&f, &[None], 0, None, now()).remove(0);
        assert!(row.weekly.is_some());
        assert_eq!(row.hourly, None);
        assert_eq!(row.age, "9H OLD");
    }

    #[test]
    fn missing_or_broken_capture_is_unknown_not_zero() {
        let dir = TestDir::new();
        std::fs::write(dir.path().join("rate_limits.json"), "{").unwrap();
        let f = [
            AccountFolder { name: "none".into(), path: dir.path().join("none") },
            AccountFolder { name: "broken".into(), path: dir.path().into() },
        ];
        for row in read_accounts(&f, &[None, None], 0, None, now()) {
            assert_eq!((row.weekly, row.hourly, row.age.as_str()), (None, None, ""));
        }
    }

    #[test]
    fn capture_without_a_timestamp_uses_the_files_age() {
        let dir = TestDir::new();
        std::fs::write(dir.path().join("rate_limits.json"), r#"{"seven_day":{"used_percentage":50}}"#).unwrap();
        let f = [AccountFolder { name: "a".into(), path: dir.path().into() }];
        let row = read_accounts(&f, &[None], 0, None, Utc::now() + Duration::hours(50)).remove(0);
        assert_eq!(row.age, "2D OLD");
        assert_eq!(row.weekly, Some(UsageWindow { percent: 0.5, reset_in: String::new() }));
    }

    #[test]
    fn shared_login_counts_once_with_the_newest_numbers() {
        let dir = TestDir::new();
        let f = [
            folder(dir.path(), "work", Duration::hours(4), 25.0),
            folder(dir.path(), "home", Duration::minutes(5), 61.0),
            folder(dir.path(), "work-2", Duration::minutes(5), 50.0),
        ];
        let logins = [LoginId::new("one"), LoginId::new("two"), LoginId::new("one")];

        let rows = read_accounts(&f, &logins, 1, None, now());
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].name.as_str(), rows[0].folders, rows[0].active), ("work", 2, false));
        assert_eq!(rows[0].weekly.as_ref().unwrap().percent, 0.5);
        assert_eq!((rows[0].age.as_str(), rows[0].select), ("", 0));

        // With its second folder active the row takes that name, and a click
        // goes on to the other folder.
        let rows = read_accounts(&f, &logins, 2, None, now());
        assert_eq!((rows[0].name.as_str(), rows[0].active, rows[0].select), ("work-2", true, 0));
    }

    #[test]
    fn only_the_active_account_shows_the_fetched_numbers() {
        let dir = TestDir::new();
        let f = [
            folder(dir.path(), "work", Duration::hours(9), 25.0),
            folder(dir.path(), "home", Duration::hours(9), 61.0),
        ];
        let live = ApiUsage {
            weekly_percent: 0.3,
            hourly_percent: 0.1,
            hourly_reset_at: Some(now() + Duration::hours(2)),
            ..ApiUsage::unavailable()
        };

        let rows = read_accounts(&f, &[None, None], 0, Some((&f[0].path, &live)), now());
        assert_eq!(rows[0].weekly, Some(UsageWindow { percent: 0.3, reset_in: String::new() }));
        assert_eq!(rows[0].hourly, Some(UsageWindow { percent: 0.1, reset_in: "2H 0M".into() }));
        assert_eq!(rows[0].age, "");
        assert_eq!((rows[1].weekly.as_ref().unwrap().percent, rows[1].age.as_str()), (0.61, "9H OLD"));

        // Numbers of the account that was active before a switch are not shown.
        let rows = read_accounts(&f, &[None, None], 1, Some((&f[0].path, &live)), now());
        assert_eq!(rows[0].weekly.as_ref().unwrap().percent, 0.25);
        assert_eq!(rows[1].weekly.as_ref().unwrap().percent, 0.61);

        // Unless both folders have the same login, and so the same limit.
        let logins = [LoginId::new("one"), LoginId::new("one")];
        let rows = read_accounts(&f, &logins, 1, Some((&f[0].path, &live)), now());
        assert_eq!((rows.len(), rows[0].name.as_str()), (1, "home"));
        assert_eq!(rows[0].weekly.as_ref().unwrap().percent, 0.3);
    }

    #[test]
    fn shared_login_skips_a_newer_capture_without_a_running_window() {
        let dir = TestDir::new();
        let f = [
            folder(dir.path(), "work", Duration::hours(2), 40.0),
            folder(dir.path(), "work-2", Duration::minutes(5), 50.0),
        ];
        let ended = format!(
            r#"{{"captured_at":{},"rate_limits":{{"seven_day":{{"used_percentage":90,"resets_at":{}}}}}}}"#,
            (now() - Duration::minutes(5)).timestamp_millis(),
            (now() - Duration::minutes(1)).timestamp(),
        );
        std::fs::write(f[1].path.join("rate_limits.json"), ended).unwrap();
        let logins = [LoginId::new("one"), LoginId::new("one")];

        let row = read_accounts(&f, &logins, 0, None, now()).remove(0);
        assert_eq!(row.weekly.unwrap().percent, 0.4);
        assert_eq!(row.age, "2H OLD");
    }

    #[test]
    fn unknown_logins_are_never_merged_but_one_path_is() {
        let f = |n: &str, p: &str| AccountFolder { name: n.into(), path: p.into() };
        let folders = [f("a", "/x/a"), f("b", "/x/b"), f("a again", "/x/a")];
        assert_eq!(group_folders(&folders, &[None, None, None]), vec![vec![0, 2], vec![1]]);
        let empty = [LoginId::new(""), LoginId::new("")];
        assert_eq!(group_folders(&folders[..2], &empty), vec![vec![0], vec![1]]);
        assert_eq!(group_folders(&folders[..2], &[]), vec![vec![0], vec![1]]);
    }

    #[test]
    fn age_labels() {
        let label = |m| age_label(Duration::minutes(m));
        assert_eq!(label(-90), ""); // a clock that ran ahead
        assert_eq!(label(59), "");
        assert_eq!(label(60), "1H OLD");
        assert_eq!(label(23 * 60 + 59), "23H OLD");
        assert_eq!(label(24 * 60), "1D OLD");
    }
}
