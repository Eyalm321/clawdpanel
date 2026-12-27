//! Fits the row of all accounts into the room left of the radio, monitor, theme
//! and pin controls, which never move. Plain Rust, no Slint types.
//!
//! As the room shrinks the row gives up, in this order: the meters, the model and
//! BUSY/IDLE, the ends of long names, the 5-hour reset, half of the radio's title,
//! the ages (old numbers stay pale), the weekly reset, and last whole accounts,
//! which are then counted as "+2".

use crate::bar::BAR_CHARS;

/// Names are not cut below this many characters.
const MIN_NAME: usize = 4;
/// Room the radio title gives up (`RadioCluster` halves its 168px viewport).
const RADIO_GIVES: f32 = 84.0;
/// Left free at the end. `text` already rounds up as Slint does, so this only
/// covers a stray pixel.
const SLACK: f32 = 2.0;

/// The texts of one account.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RowText {
    pub name: String,
    /// "×2" for a login with two folders, else empty.
    pub badge: String,
    /// `None` when the segment is switched off.
    pub weekly: Option<CellText>,
    pub hourly: Option<CellText>,
    pub age: String,
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CellText {
    pub value: String,
    pub reset: String,
}

/// What of the row is drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct Fit {
    pub meters: bool,
    pub model: bool,
    pub hourly_reset: bool,
    pub wide_radio: bool,
    pub ages: bool,
    pub weekly_reset: bool,
    /// Indexes of the accounts drawn, with the names as drawn.
    pub shown: Vec<(usize, String)>,
    /// Accounts there was no room for.
    pub hidden: usize,
}

/// `tail` holds the model and status texts, `room` is in logical px with the
/// radio title at full width, and `radio` tells whether the radio is shown.
pub fn fit(rows: &[RowText], tail: [&str; 2], room: f32, radio: bool) -> Fit {
    let mut f = Fit {
        meters: true,
        model: true,
        hourly_reset: true,
        wide_radio: true,
        ages: true,
        weekly_reset: true,
        shown: rows.iter().enumerate().map(|(i, r)| (i, r.name.clone())).collect(),
        hidden: 0,
    };
    let steps: [fn(&mut Fit); 7] = [
        |_| (),
        |f| f.meters = false,
        |f| f.model = false,
        |f| f.hourly_reset = false,
        |f| f.wide_radio = false,
        |f| f.ages = false,
        |f| f.weekly_reset = false,
    ];
    for step in steps {
        step(&mut f);
        let room = room + if radio && !f.wide_radio { RADIO_GIVES } else { 0.0 };
        if fit_names(&mut f, rows, tail, room) {
            return f;
        }
    }
    // Drop accounts from the end, but never the active one.
    let room = room + if radio { RADIO_GIVES } else { 0.0 };
    while f.shown.len() > 1 {
        let last = f.shown.iter().rposition(|&(i, _)| !rows[i].active).unwrap_or(0);
        f.shown.remove(last);
        f.hidden += 1;
        if fit_names(&mut f, rows, tail, room) {
            break;
        }
    }
    f
}

/// Sets the longest names that fit; names are cut only once the model is gone.
fn fit_names(f: &mut Fit, rows: &[RowText], tail: [&str; 2], room: f32) -> bool {
    let shown: Vec<usize> = f.shown.iter().map(|&(i, _)| i).collect();
    let names: Vec<&str> = shown.iter().map(|&i| rows[i].name.as_str()).collect();
    let longest = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let shortest = if f.model { longest } else { MIN_NAME.min(longest) };
    for cap in (shortest..=longest).rev() {
        f.shown = shown.iter().copied().zip(shorten(&names, cap)).collect();
        if width(f, rows, tail) + SLACK <= room {
            return true;
        }
    }
    false
}

/// Cuts names to `cap` characters. Where that makes two names equal, the cut ones
/// keep their last character, so "client-1" and "client-2" stay apart. A cut name
/// does not end in the dash or space between two words.
fn shorten(names: &[&str], cap: usize) -> Vec<String> {
    let cut = |n: &str| {
        let short: String = n.chars().take(cap).collect();
        match short.trim_end_matches(['-', '_', ' ']) {
            word if short != *n && !word.is_empty() => word.to_string(),
            _ => short,
        }
    };
    names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let short = cut(n);
            let clash = names.iter().enumerate().any(|(j, m)| j != i && m != n && cut(m) == short);
            match n.chars().last() {
                Some(last) if clash && short != **n => {
                    n.chars().take(cap - 1).chain([last]).collect()
                }
                _ => short,
            }
        })
        .collect()
}

/// Width of `text` in the bar's font: Cascadia Mono is 1200/2048 em wide and
/// `Glyph` adds 0.22px per character. Slint rounds each text up to a whole pixel.
fn text(text: &str, size: f32) -> f32 {
    (text.chars().count() as f32 * (size * 1200.0 / 2048.0 + 0.22)).ceil()
}

/// A "·" separator: 8px glyph with 5px on each side.
fn sep() -> f32 {
    10.0 + (8.0_f32 * 1200.0 / 2048.0).ceil()
}

/// The meter: two texts, its filled and its empty part.
fn meter() -> f32 {
    (BAR_CHARS as f32 * (11.0 * 1200.0 / 2048.0 - 0.11)).ceil() + 1.0
}

/// Width of the row as `AccountCell` and `BarWindow` in `bar.slint` lay it out.
fn width(f: &Fit, rows: &[RowText], tail: [&str; 2]) -> f32 {
    let cell = |label: &str, c: &CellText, reset: bool| {
        let mut w = GAP + text(label, 11.0) + INNER + text(&c.value, 11.0);
        if f.meters {
            w += INNER + meter();
        }
        if reset && !c.reset.is_empty() {
            w += INNER + text(&c.reset, 11.0);
        }
        w
    };
    let mut w = 0.0;
    for (n, (i, name)) in f.shown.iter().enumerate() {
        let r = &rows[*i];
        w += if n > 0 { sep() } else { 0.0 } + 10.0 + text(name, 11.0);
        if !r.badge.is_empty() {
            w += INNER + text(&r.badge, 10.0);
        }
        if let Some(c) = &r.weekly {
            w += cell("W", c, f.weekly_reset);
        }
        if let Some(c) = &r.hourly {
            w += cell("5H", c, f.hourly_reset);
        }
        if f.ages && !r.age.is_empty() {
            w += GAP + text(&r.age, 9.0);
        }
    }
    if f.hidden > 0 {
        w += sep() + 10.0 + text(&format!("+{}", f.hidden), 11.0);
    }
    if f.model {
        w += tail.iter().map(|t| sep() + 10.0 + text(t, 11.0)).sum::<f32>();
    }
    w
}

/// Between the parts of an account, and inside "W 24% 3D 4H".
const GAP: f32 = 7.0;
const INNER: f32 = 4.0;

#[cfg(test)]
mod tests {
    use super::*;

    const TAIL: [&str; 2] = ["OPUS 5.6", "BUSY"];
    /// Room for the row. On screen the mascot and the controls take about 660px with
    /// one radio station; 702 keeps a margin.
    const LAPTOP: f32 = 1536.0 - 702.0;
    const WIDE: f32 = 2560.0 - 702.0;

    fn row(name: &str, badge: &str, active: bool) -> RowText {
        RowText {
            name: name.into(),
            badge: badge.into(),
            weekly: Some(CellText { value: "88%".into(), reset: "3D 14H".into() }),
            hourly: Some(CellText { value: "72%".into(), reset: "2H 50M".into() }),
            age: String::new(),
            active,
        }
    }

    fn five(names: [&str; 5]) -> Vec<RowText> {
        let mut rows: Vec<_> = names.iter().enumerate().map(|(i, n)| row(n, "", i == 0)).collect();
        rows[0].badge = "×2".into();
        rows[2].badge = "×2".into();
        rows[4].hourly = Some(CellText { value: "---".into(), reset: String::new() });
        rows[4].age = "9H OLD".into();
        rows
    }

    const SHORT: [&str; 5] = ["WORK", "HOME", "LAB", "SPARE", "TEST"];
    const LONG: [&str; 5] =
        ["CONSULTING-WORK", "PERSONAL-PROJECTS", "RESEARCH-LAB", "SPARE-ACCOUNT", "TEST-ACCOUNT"];

    /// The width taken, with what the radio title gave up counted as room.
    fn taken(f: &Fit, rows: &[RowText]) -> f32 {
        width(f, rows, TAIL) - if f.wide_radio { 0.0 } else { RADIO_GIVES }
    }

    #[test]
    fn everything_shows_when_there_is_room() {
        let rows = five(SHORT)[..4].to_vec();
        let f = fit(&rows, TAIL, WIDE, true);
        assert!(f.meters && f.model && f.hourly_reset && f.wide_radio && f.ages && f.weekly_reset);
        assert_eq!(f.shown.len(), 4);
        assert_eq!(f.hidden, 0);
    }

    #[test]
    fn five_logins_keep_every_number_on_a_laptop() {
        for names in [SHORT, LONG] {
            let rows = five(names);
            let f = fit(&rows, TAIL, LAPTOP, true);
            assert!(taken(&f, &rows) <= LAPTOP, "{names:?}: {f:?}");
            assert_eq!(f.hidden, 0, "{names:?}");
            assert!(f.weekly_reset, "{names:?}");
            assert!(f.shown.iter().all(|(_, n)| n.chars().count() >= 3), "{names:?}: {f:?}");
        }
    }

    #[test]
    fn never_wider_than_the_room_and_gives_way_in_order() {
        let rows = five(LONG);
        let mut last = 0;
        for room in (200..2400).rev() {
            let f = fit(&rows, TAIL, room as f32, true);
            assert!(taken(&f, &rows) <= room as f32, "at {room}: {f:?}");
            let flags = [f.meters, f.model, f.hourly_reset, f.wide_radio, f.ages, f.weekly_reset];
            let given = flags.iter().filter(|kept| !**kept).count();
            assert!(flags[..given].iter().all(|kept| !kept), "at {room}: {f:?}");
            assert!(given >= last, "at {room}: something came back");
            last = given;
            if f.shown.iter().any(|(i, n)| *n != rows[*i].name) {
                assert!(!f.model, "names are cut only after the model is gone");
            }
        }
    }

    #[test]
    fn names_are_cut_before_the_hourly_reset_goes() {
        let rows = five(LONG)[..3].to_vec();
        let f = fit(&rows, TAIL, LAPTOP, true);
        assert!(f.hourly_reset && !f.model, "{f:?}");
        assert!(f.shown.iter().any(|(i, n)| *n != rows[*i].name), "{f:?}");
    }

    #[test]
    fn the_active_account_is_never_dropped() {
        let mut rows = five(SHORT);
        rows[0].active = false;
        rows[4].active = true;
        let f = fit(&rows, TAIL, 200.0, true);
        assert!(f.shown.iter().any(|&(i, _)| i == 4), "{f:?}");
        assert_eq!(f.hidden + f.shown.len(), 5);
        assert!(f.hidden > 0);
    }

    #[test]
    fn cut_names_stay_apart() {
        assert_eq!(shorten(&["CLIENT-1", "CLIENT-2", "HOME"], 4), ["CLI1", "CLI2", "HOME"]);
        assert_eq!(shorten(&["WORK", "WORKSHOP"], 4), ["WORK", "WORP"]);
        assert_eq!(shorten(&["ÄÖÜÄÖÜ"], 4), ["ÄÖÜÄ"]);
        assert_eq!(shorten(&["TEST-ACCOUNT", "HOME-"], 5), ["TEST", "HOME-"]);
        assert_eq!(shorten(&["TEST-ACCOUNT", "TEST"], 5), ["TESTT", "TEST"]);
        assert_eq!(shorten(&["------"], 4), ["----"]);
    }

    /// 175px is the highlighted account in a screenshot of the bar.
    #[test]
    fn the_width_is_the_one_on_screen() {
        let mut work = row("WORK", "×2", true);
        work.weekly = Some(CellText { value: "24%".into(), reset: "3D 4H".into() });
        let mut f = fit(&[work.clone()], TAIL, WIDE, true);
        (f.meters, f.model, f.hourly_reset) = (false, false, false);
        assert_eq!(width(&f, &[work], TAIL), 175.0);
    }
}
