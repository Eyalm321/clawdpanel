//! Tells whether two Claude folders are signed in to the same login.
//!
//! The answer is one id in `.claude.json`. That file can also hold keys of MCP
//! servers, so only the id is parsed, a failure carries no detail (a parser's
//! message can quote the file), and the id has no `Debug` and never leaves this
//! crate.

use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_BYTES: u64 = 20 * 1024 * 1024;
/// A login changes rarely and the file can be megabytes: look again this often.
const REFRESH: Duration = Duration::from_secs(600);

/// Opaque: it can only be compared.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginId(String);

impl LoginId {
    pub(crate) fn new(id: &str) -> Option<Self> {
        (!id.is_empty()).then(|| Self(id.to_string()))
    }
}

#[derive(Deserialize)]
struct ClaudeJson {
    #[serde(rename = "oauthAccount")]
    oauth_account: Option<OauthAccount>,
}

#[derive(Deserialize)]
struct OauthAccount {
    #[serde(rename = "accountUuid")]
    account_uuid: Option<String>,
}

/// The login of a configured folder; `None` when it cannot be told.
fn read_login(folder: &Path) -> Option<LoginId> {
    let file = std::fs::File::open(claude_json(folder)).ok()?;
    let mut data = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut data).ok()?;
    if data.len() as u64 > MAX_BYTES {
        return None;
    }
    let parsed: ClaudeJson = serde_json::from_slice(&data).ok()?;
    LoginId::new(&parsed.oauth_account?.account_uuid?)
}

/// Claude Code keeps the default folder's file beside it, any other one's inside.
fn claude_json(folder: &Path) -> PathBuf {
    match crate::default_account_path() {
        Some(default) if default == folder => default.with_extension("json"),
        _ => folder.join(".claude.json"),
    }
}

/// The logins of the configured folders, kept in memory between looks.
#[derive(Default)]
pub struct Logins {
    seen: Vec<(PathBuf, Instant, Option<LoginId>)>,
}

impl Logins {
    /// One entry per folder, in order.
    pub fn of<'a>(&mut self, folders: impl Iterator<Item = &'a Path>) -> Vec<Option<LoginId>> {
        let old = std::mem::take(&mut self.seen);
        for folder in folders {
            let known = old
                .iter()
                .find(|(path, at, _)| path == folder && at.elapsed() < REFRESH)
                .cloned();
            self.seen.push(known.unwrap_or_else(|| {
                (folder.to_path_buf(), Instant::now(), read_login(folder))
            }));
        }
        self.seen.iter().map(|(_, _, id)| id.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;

    const FAKE_KEY: &str = "fake-key-for-this-test";

    fn login_of(text: &str) -> Option<LoginId> {
        let dir = TestDir::new();
        std::fs::write(dir.path().join(".claude.json"), text).unwrap();
        read_login(dir.path())
    }

    #[test]
    fn takes_the_id_and_nothing_else() {
        let id = login_of(&format!(
            r#"{{"mcpServers":{{"x":{{"env":{{"KEY":"{FAKE_KEY}"}}}}}},"oauthAccount":{{"accountUuid":"id-1","emailAddress":"a@example.com"}}}}"#
        ));
        assert!(id.unwrap().0 == "id-1");
    }

    // Each failure is a bare `None`: there is no text the key could be in.
    #[test]
    fn a_wrong_type_or_a_cut_file_is_unknown() {
        for text in [
            format!(r#"{{"oauthAccount":{{"accountUuid":{{"KEY":"{FAKE_KEY}"}}}}}}"#),
            format!(r#"{{"oauthAccount":"{FAKE_KEY}"}}"#),
            format!(r#"{{"oauthAccount":{{"accountUuid":"id-1"}},"mcpServers":{{"KEY":"{FAKE_KEY}"#),
        ] {
            assert!(login_of(&text).is_none());
        }
    }

    #[test]
    fn a_missing_or_empty_id_is_unknown() {
        for text in ["{}", r#"{"oauthAccount":{}}"#, r#"{"oauthAccount":{"accountUuid":""}}"#] {
            assert!(login_of(text).is_none());
        }
        assert!(read_login(Path::new("testdata/no-such-folder")).is_none());
    }

    #[test]
    fn a_file_over_the_limit_is_unknown() {
        let pad = " ".repeat(MAX_BYTES as usize);
        assert!(login_of(&format!(r#"{{"oauthAccount":{{"accountUuid":"id-1"}}}}{pad}"#)).is_none());
    }

    #[test]
    fn the_default_folder_has_its_file_beside_it() {
        let default = crate::default_account_path().unwrap();
        assert_eq!(claude_json(&default), default.parent().unwrap().join(".claude.json"));
        assert_eq!(claude_json(Path::new("/x/work")), Path::new("/x/work/.claude.json"));
    }

    #[test]
    fn remembers_a_folder_between_looks() {
        let dir = TestDir::new();
        let file = dir.path().join(".claude.json");
        std::fs::write(&file, r#"{"oauthAccount":{"accountUuid":"id-1"}}"#).unwrap();
        let mut logins = Logins::default();
        assert!(logins.of([dir.path()].into_iter())[0].is_some());
        std::fs::remove_file(&file).unwrap();
        assert!(logins.of([dir.path()].into_iter())[0].is_some());
    }
}
