//! Usage capture: the status line command that saves the numbers Claude Code hands it
//! to the account folder's `rate_limits.json`, and the change to that folder's
//! `settings.json` that turns it on or off.
//!
//! A change is worked out first ([`plan`]), so the user can see it, and written later
//! ([`Change::write`]). It touches the `statusLine` entry alone: the rest of the file
//! keeps every byte. A status line that is not ours is never changed.

use std::fs;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

const KEY: &str = "statusLine";

/// Saves to the folder the session uses, so one text is right for every folder. The
/// installers and the README hold the same text.
pub const COMMAND: &str = concat!(
    "node -e \"const fs=require('fs');const p=require('path');const os=require('os');",
    "const d=fs.readFileSync(0,'utf-8');if(d){const parsed=JSON.parse(d);",
    "fs.writeFileSync(p.join(process.env.CLAUDE_CONFIG_DIR||p.join(os.homedir(),'.claude'),'rate_limits.json'),",
    "JSON.stringify({...parsed,captured_at:Date.now()}))}\""
);

/// The command up to 2.2.13. It always saves to the default folder.
const OLD_COMMAND: &str = concat!(
    "node -e \"const fs=require('fs');const p=require('path');const os=require('os');",
    "const d=fs.readFileSync(0,'utf-8');if(d){const parsed=JSON.parse(d);",
    "fs.writeFileSync(p.join(os.homedir(),'.claude','rate_limits.json'),",
    "JSON.stringify({...parsed,captured_at:Date.now()}))}\""
);

/// What an account folder's status line does for the usage numbers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Capture {
    On,
    Off,
    /// The user's own status line. Whether it saves the numbers is not known.
    Own,
}

/// A change to one `settings.json`, not written yet.
#[derive(Debug, PartialEq)]
pub struct Change {
    /// The file itself, where a link leads.
    pub file: PathBuf,
    /// The entry that goes and the one that comes, as they stand in the file.
    pub removed: Option<String>,
    pub added: Option<String>,
    /// `None`: there is no file yet.
    before: Option<String>,
    after: String,
}

/// Reads whether usage capture is on in `folder`.
pub fn status(folder: &Path) -> Result<Capture, String> {
    let (_, text) = read(folder)?;
    Ok(capture_of(parse(text.as_deref())?.get(KEY), is_default(folder)))
}

/// Works out the change that turns usage capture on or off in `folder`.
pub fn plan(folder: &Path, on: bool) -> Result<Change, String> {
    let (file, before) = read(folder)?;
    plan_for(file, before, on, is_default(folder))
}

impl Change {
    /// Writes the change, unless the file is another one than when it was planned.
    /// Returns where the copy of the old file is, if there was one.
    pub fn write(&self) -> Result<Option<PathBuf>, String> {
        if read_file(&self.file)? != self.before {
            return Err("The file has changed in the meantime. Please look at the change again.".into());
        }
        let failed = |what: &str, e: io::Error| format!("{what} failed: {e}");
        let mut permissions = None;
        let mut copy = None;
        if let Some(before) = &self.before {
            let old = fs::metadata(&self.file).map_err(|e| failed("Reading the file", e))?.permissions();
            if old.readonly() {
                return Err("The file is read-only.".into());
            }
            let mut number = 1;
            let mut path = beside(&self.file, ".before-clawdpanel-1");
            while path.exists() {
                number += 1;
                path = beside(&self.file, &format!(".before-clawdpanel-{number}"));
            }
            write_new(&path, before, Some(&old)).map_err(|e| failed("Keeping a copy", e))?;
            permissions = Some(old);
            copy = Some(path);
        }
        let new = beside(&self.file, &format!(".clawdpanel-{}.tmp", std::process::id()));
        write_new(&new, &self.after, permissions.as_ref())
            .and_then(|()| fs::rename(&new, &self.file).inspect_err(|_| drop(fs::remove_file(&new))))
            .map_err(|e| failed("Writing the file", e))?;
        Ok(copy)
    }
}

fn is_default(folder: &Path) -> bool {
    crate::default_account_path().is_some_and(|default| default == folder)
}

fn capture_of(line: Option<&Value>, default_folder: bool) -> Capture {
    match line {
        None | Some(Value::Null) => Capture::Off,
        Some(line) => match line.get("command").and_then(Value::as_str) {
            Some(COMMAND) => Capture::On,
            Some(OLD_COMMAND) if default_folder => Capture::On,
            Some(OLD_COMMAND) => Capture::Off,
            _ => Capture::Own,
        },
    }
}

fn plan_for(file: PathBuf, before: Option<String>, on: bool, default_folder: bool) -> Result<Change, String> {
    let mut wanted = parse(before.as_deref())?;
    match (capture_of(wanted.get(KEY), default_folder), on) {
        (Capture::Own, _) => return Err("This folder has a status line of its own. It stays as it is.".into()),
        (Capture::On, true) => return Err("Usage capture is on already.".into()),
        (Capture::Off, false) => return Err("Usage capture is off already.".into()),
        _ => {}
    }
    let text = before.as_deref().filter(|text| !text.trim().is_empty()).unwrap_or("{}\n");
    let entries = entries(text);
    let mut ours = entries.iter().enumerate().filter(|(_, (key, _))| key == KEY).map(|(i, _)| i);
    let at = ours.next();
    if ours.next().is_some() {
        return Err(format!("{KEY} stands in the file twice."));
    }

    let removed = at.map(|i| text[entries[i].1.clone()].trim().to_string());
    let mut added = None;
    let mut after = text.to_string();
    if on {
        // An old command of ours may have settings beside it, such as a padding.
        let mut line = wanted.get(KEY).and_then(Value::as_object).cloned().unwrap_or_default();
        line.insert("type".into(), json!("command"));
        line.insert("command".into(), json!(COMMAND));
        let entry = entry_text(&line);
        wanted.insert(KEY.into(), Value::Object(line));
        match at {
            Some(i) => {
                let range = trimmed(text, entries[i].1.clone());
                after.replace_range(range, &entry);
            }
            None => {
                let start = text.find('{').map_or(0, |brace| brace + 1);
                let end = if entries.is_empty() { "\n" } else { "," };
                after.insert_str(start, &format!("\n  {entry}{end}"));
            }
        }
        added = Some(entry);
    } else if let Some(i) = at {
        wanted.remove(KEY);
        let range = entries[i].1.clone();
        // With its comma: the one behind it, or the one before it if it is the last.
        let range = if i + 1 < entries.len() {
            range.start..range.end + 1
        } else {
            range.start - usize::from(i > 0)..trimmed(text, range).end
        };
        after.replace_range(range, "");
    }
    // Whatever the file looks like: nothing but this entry may differ.
    if parse(Some(&after))? != wanted {
        return Err("This file cannot be changed safely. Please change it by hand.".into());
    }
    Ok(Change { file, removed, added, before, after })
}

/// The entry as it stands in the file, two spaces deep.
fn entry_text(line: &Map<String, Value>) -> String {
    let text = serde_json::to_string_pretty(line).unwrap_or_default();
    format!("\"{KEY}\": {}", text.replace('\n', "\n  "))
}

/// `settings.json` of `folder`, where a link leads, and its text if there is one.
fn read(folder: &Path) -> Result<(PathBuf, Option<String>), String> {
    if !folder.is_dir() {
        return Err("This account's folder does not exist.".into());
    }
    let link = folder.join("settings.json");
    let file = match fs::canonicalize(&link) {
        Ok(file) => file,
        // A link that leads nowhere is not ours to fill.
        Err(_) if link.is_symlink() => return Err("settings.json is a link that leads nowhere.".into()),
        Err(_) => link,
    };
    let text = read_file(&file)?;
    Ok((file, text))
}

fn read_file(file: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("settings.json cannot be read: {e}")),
    }
}

fn parse(text: Option<&str>) -> Result<Map<String, Value>, String> {
    match text.map(str::trim) {
        None | Some("") => Ok(Map::new()),
        // Without the reason: serde's text could show a piece of the file.
        Some(text) => serde_json::from_str(text).map_err(|_| "settings.json is not a valid JSON object.".into()),
    }
}

/// Name and place of each entry of the outermost object in `text`, which is valid
/// JSON. A place reaches from the character behind the last `{` or `,` to the next
/// `,` or `}`.
fn entries(text: &str) -> Vec<(String, Range<usize>)> {
    let mut found = Vec::new();
    let (mut depth, mut start) = (0, 0);
    let (mut in_string, mut escaped) = (false, false);
    for (at, byte) in text.bytes().enumerate() {
        if in_string {
            in_string = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
            continue;
        }
        let ends = depth == 1 && matches!(byte, b',' | b'}');
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
        if ends {
            let name = serde_json::Deserializer::from_str(&text[start..at]).into_iter::<String>().next();
            if let Some(Ok(name)) = name {
                found.push((name, start..at));
            }
        }
        if ends || (byte == b'{' && depth == 1) {
            start = at + 1;
        }
    }
    found
}

fn trimmed(text: &str, range: Range<usize>) -> Range<usize> {
    let part = &text[range.clone()];
    let start = range.start + part.len() - part.trim_start().len();
    start..start + part.trim().len()
}

fn beside(file: &Path, ending: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(ending);
    name.into()
}

/// Writes a file that must not exist yet. The settings can hold keys, so it is never
/// open to more people than the old file.
fn write_new(path: &Path, text: &str, permissions: Option<&fs::Permissions>) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    let written = file.write_all(text.as_bytes()).and_then(|()| match permissions {
        Some(permissions) => file.set_permissions(permissions.clone()),
        None => Ok(()),
    });
    written.and_then(|()| file.sync_all()).inspect_err(|_| drop(fs::remove_file(path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;

    const FOREIGN: &str = r#"{"statusLine": {"type": "command", "command": "mine > rate_limits.json"}}"#;

    fn folder(settings: &str) -> TestDir {
        let dir = TestDir::new();
        fs::write(dir.path().join("settings.json"), settings).unwrap();
        dir
    }

    fn text(dir: &TestDir) -> String {
        fs::read_to_string(dir.path().join("settings.json")).unwrap()
    }

    fn names(dir: &TestDir) -> Vec<String> {
        let mut names: Vec<_> =
            fs::read_dir(dir.path()).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn with_line(command: &str) -> String {
        json!({"statusLine": {"type": "command", "command": command, "padding": 1}, "model": "opus"}).to_string()
    }

    #[test]
    fn on_and_off_again_gives_the_same_bytes() {
        for before in [
            "{\"model\":\"opus\"}",
            "{\n    \"b\": 1.10,\n    \"a\": [\"},{\\\"\", {\"statusLine\": 2}],\r\n\t\"é\": \"\\\\\"\n}\n",
            "{\n  \"model\": \"opus\",\n  \"env\": {\"N\": 12345678901234567890123}\n}",
        ] {
            let dir = folder(before);
            assert_eq!(status(dir.path()), Ok(Capture::Off));
            let change = plan(dir.path(), true).unwrap();
            assert_eq!((text(&dir).as_str(), names(&dir).len()), (before, 1), "a plan writes nothing");
            let copy = change.write().unwrap().unwrap();
            assert_eq!(fs::read_to_string(copy).unwrap(), before);
            assert_eq!(status(dir.path()), Ok(Capture::On));
            let added = change.added.unwrap();
            assert_eq!(text(&dir), before.replacen('{', &format!("{{\n  {added},"), 1));

            let change = plan(dir.path(), false).unwrap();
            assert_eq!((change.removed, &change.added), (Some(added), &None));
            plan(dir.path(), false).unwrap().write().unwrap();
            assert_eq!(text(&dir), before);
        }
    }

    #[test]
    fn a_missing_or_empty_file_is_filled() {
        for before in [None, Some(""), Some("{}"), Some(" { } ")] {
            let dir = before.map_or_else(TestDir::new, folder);
            let copy = plan(dir.path(), true).unwrap().write().unwrap();
            assert_eq!(copy.is_some(), before.is_some());
            let settings: Value = serde_json::from_str(&text(&dir)).unwrap();
            assert_eq!(settings, json!({"statusLine": {"type": "command", "command": COMMAND}}));
            plan(dir.path(), false).unwrap().write().unwrap();
            assert_eq!(parse(Some(&text(&dir))), Ok(Map::new()));
        }
    }

    #[test]
    fn an_entry_is_taken_out_wherever_it_stands() {
        let line = format!("\"statusLine\": {}", json!({"type": "command", "command": COMMAND}));
        for (before, after) in [
            (format!("{{ {line}, \"a\": 1, \"b\": 2 }}"), "{ \"a\": 1, \"b\": 2 }"),
            (format!("{{ \"a\": 1, {line}, \"b\": 2 }}"), "{ \"a\": 1, \"b\": 2 }"),
            (format!("{{ \"a\": 1, \"b\": 2, {line} }}"), "{ \"a\": 1, \"b\": 2 }"),
            (format!("{{\n  {line}\n}}\n"), "{\n}\n"),
        ] {
            let dir = folder(&before);
            plan(dir.path(), false).unwrap().write().unwrap();
            assert_eq!(text(&dir), after);
        }
    }

    #[test]
    fn a_status_line_of_the_users_own_stays() {
        for own in [FOREIGN, r#"{"statusLine": "text"}"#, r#"{"statusLine": {"command": 1}}"#] {
            let dir = folder(own);
            assert_eq!(status(dir.path()), Ok(Capture::Own));
            for on in [true, false] {
                assert!(plan(dir.path(), on).unwrap_err().contains("of its own"));
            }
        }
    }

    #[test]
    fn the_old_command_counts_only_in_the_default_folder() {
        let before = Some(with_line(OLD_COMMAND));
        let line = parse(before.as_deref()).unwrap().remove(KEY);
        assert_eq!(capture_of(line.as_ref(), true), Capture::On);
        assert_eq!(capture_of(line.as_ref(), false), Capture::Off);

        let change = plan_for(PathBuf::new(), before.clone(), true, false).unwrap();
        assert_eq!(parse(Some(&change.after)), parse(Some(&with_line(COMMAND))));
        assert_eq!(change.after, format!("{{\"model\":\"opus\",{}}}", change.added.unwrap()));
        assert!(change.removed.unwrap().contains("os.homedir(),'.claude','rate_limits.json'"));

        let change = plan_for(PathBuf::new(), before, false, true).unwrap();
        assert_eq!(change.after, r#"{"model":"opus"}"#);
    }

    #[test]
    fn a_file_that_changed_since_is_left() {
        let dir = folder("{}");
        let change = plan(dir.path(), true).unwrap();
        fs::write(dir.path().join("settings.json"), FOREIGN).unwrap();
        assert!(change.write().unwrap_err().contains("changed"));
        assert_eq!((text(&dir).as_str(), names(&dir).len()), (FOREIGN, 1));

        let dir = TestDir::new();
        let change = plan(dir.path(), true).unwrap();
        fs::write(dir.path().join("settings.json"), FOREIGN).unwrap();
        assert!(change.write().is_err());
        assert_eq!(text(&dir), FOREIGN);
    }

    #[test]
    fn a_file_that_cannot_be_changed_safely_is_left() {
        let twice = format!("{{{0},{0}}}", format_args!("\"statusLine\":{}", json!({"command": COMMAND})));
        for bad in ["{ \"key\": secret", "[1]", "\"text\"", "// note\n{}", &twice] {
            let dir = folder(bad);
            for on in [true, false] {
                let error = plan(dir.path(), on).unwrap_err();
                assert!(!error.contains("secret"), "{error}");
            }
        }
        assert!(status(Path::new("/no/such/folder")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_stays_and_the_rights_stay() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let (dir, other) = (TestDir::new(), TestDir::new());
        let target = other.path().join("mine.json");
        fs::write(&target, "{}").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&target, dir.path().join("settings.json")).unwrap();
        let copy = plan(dir.path(), true).unwrap().write().unwrap().unwrap();
        assert!(dir.path().join("settings.json").is_symlink());
        assert_eq!(status(dir.path()), Ok(Capture::On));
        for file in [&target, &copy] {
            assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o640);
        }

        fs::set_permissions(&target, fs::Permissions::from_mode(0o440)).unwrap();
        assert!(plan(dir.path(), false).unwrap().write().unwrap_err().contains("read-only"));
        fs::remove_file(&target).unwrap();
        assert!(status(dir.path()).unwrap_err().contains("leads nowhere"));
    }

    #[test]
    fn the_readme_shows_the_same_command() {
        let readme = include_str!("../../../README.md");
        assert!(readme.contains(&format!("\"command\": {}", json!(COMMAND))));
    }
}
