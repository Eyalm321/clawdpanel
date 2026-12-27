//! The bar's row of all accounts: keeps the last read usage on the UI thread and
//! pushes what fits onto the `ClaudeBar` global. With fewer than two logins the
//! row stays off and the bar shows the active account alone.

use clawdpanel_claude_core::{AccountUsage, UsageWindow};
use clawdpanel_ui::accounts::{fit, CellText, Fit, RowText};
use clawdpanel_ui::{bar, AccountRow, BarWindow, ClaudeBar, UsageCell};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;

/// Shown for a window that is unknown or has ended since the capture.
const UNKNOWN: &str = "---";

thread_local! {
    static USAGE: RefCell<Vec<AccountUsage>> = const { RefCell::new(Vec::new()) };
    /// What the bar shows now: an unchanged row is not pushed again.
    static SHOWN: RefCell<Option<(Vec<AccountUsage>, Vec<RowText>, Fit)>> =
        const { RefCell::new(None) };
}

/// Takes newly read usage and redraws the row.
pub fn show(bar: &BarWindow, usage: Vec<AccountUsage>) {
    USAGE.with(|u| *u.borrow_mut() = usage);
    refit(bar);
}

/// Draws the row for the room, the switches and the model as they are now.
pub fn refit(bar: &BarWindow) {
    let g = bar.global::<ClaudeBar>();
    let usage = USAGE.with(|u| u.borrow().clone());
    if usage.len() < 2 {
        SHOWN.with(|s| *s.borrow_mut() = None);
        g.set_all_accounts(false);
        g.set_wide_radio(true);
        return;
    }

    let rows: Vec<RowText> = usage
        .iter()
        .map(|a| row_text(a, g.get_show_weekly(), g.get_feature_hourly()))
        .collect();
    let model = g.get_data().primary_model;
    let tail = [if model.is_empty() { UNKNOWN } else { model.as_str() }, "BUSY"];
    let f = fit(&rows, tail, g.get_accounts_room(), g.get_show_radio());

    let next = Some((usage, rows, f));
    if SHOWN.with(|s| *s.borrow() == next) {
        return;
    }
    let (usage, rows, f) = next.as_ref().unwrap();
    let shown: Vec<AccountRow> =
        f.shown.iter().map(|(i, name)| account_row(&usage[*i], &rows[*i], name, f)).collect();
    g.set_accounts(ModelRc::new(VecModel::from(shown)));
    g.set_accounts_hidden(f.hidden as i32);
    g.set_accounts_meters(f.meters);
    g.set_accounts_model(f.model);
    g.set_wide_radio(f.wide_radio);
    g.set_all_accounts(true);
    SHOWN.with(|s| *s.borrow_mut() = next);
}

fn row_text(a: &AccountUsage, weekly: bool, hourly: bool) -> RowText {
    let cell = |w: &Option<UsageWindow>| match w {
        Some(w) => CellText { value: percent(w.percent), reset: w.reset_in.clone() },
        None => CellText { value: UNKNOWN.into(), reset: String::new() },
    };
    RowText {
        name: a.name.to_uppercase(),
        badge: if a.folders > 1 { format!("×{}", a.folders) } else { String::new() },
        weekly: weekly.then(|| cell(&a.weekly)),
        hourly: hourly.then(|| cell(&a.hourly)),
        age: a.age.clone(),
        active: a.active,
    }
}

fn percent(fraction: f64) -> String {
    format!("{}%", (fraction * 100.0).round() as i64)
}

fn account_row(a: &AccountUsage, text: &RowText, name: &str, f: &Fit) -> AccountRow {
    AccountRow {
        name: name.into(),
        badge: text.badge.clone().into(),
        active: a.active,
        old: !a.age.is_empty(),
        age: if f.ages { a.age.clone() } else { String::new() }.into(),
        select: a.select as i32,
        weekly: usage_cell(&a.weekly, &text.weekly, f.weekly_reset, |p| {
            bar::weekly_warn(true, p, p >= 1.0)
        }),
        hourly: usage_cell(&a.hourly, &text.hourly, f.hourly_reset, bar::hourly_warn),
    }
}

fn usage_cell(
    window: &Option<UsageWindow>,
    text: &Option<CellText>,
    reset: bool,
    warn: impl Fn(f64) -> bar::Warn,
) -> UsageCell {
    let Some(text) = text else {
        return UsageCell::default();
    };
    let percent = window.as_ref().map_or(0.0, |w| w.percent);
    let (fill, empty) = bar::meter_parts(percent);
    let warn = warn(percent);
    UsageCell {
        shown: true,
        known: window.is_some(),
        value: text.value.clone().into(),
        reset: if reset { text.reset.clone() } else { String::new() }.into(),
        percent: percent as f32,
        warn_medium: warn == bar::Warn::Medium,
        warn_high: warn == bar::Warn::High,
        fill: fill.into(),
        empty: empty.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(weekly: Option<f64>) -> AccountUsage {
        AccountUsage {
            name: "work".into(),
            folders: 2,
            active: true,
            select: 1,
            weekly: weekly.map(|percent| UsageWindow { percent, reset_in: "3D 4H".into() }),
            hourly: None,
            age: "9H OLD".into(),
        }
    }

    #[test]
    fn row_text_follows_the_switches_and_marks_unknown_windows() {
        let r = row_text(&usage(Some(0.236)), true, true);
        assert_eq!((r.name.as_str(), r.badge.as_str()), ("WORK", "×2"));
        assert_eq!(r.weekly, Some(CellText { value: "24%".into(), reset: "3D 4H".into() }));
        assert_eq!(r.hourly, Some(CellText { value: "---".into(), reset: String::new() }));

        let r = row_text(&usage(None), false, false);
        assert_eq!((r.weekly, r.hourly), (None, None));
    }

    #[test]
    fn cells_warn_like_the_single_account_does() {
        for (percent, medium, high) in [(0.84, false, false), (0.85, true, false), (0.95, false, true)] {
            let a = usage(Some(percent));
            let text = row_text(&a, true, true);
            let c = usage_cell(&a.weekly, &text.weekly, true, |p| bar::weekly_warn(true, p, p >= 1.0));
            assert_eq!((c.warn_medium, c.warn_high), (medium, high), "{percent}");
            assert!(c.shown && c.known);
        }
        let a = usage(None);
        let text = row_text(&a, true, true);
        let c = usage_cell(&a.hourly, &text.hourly, true, bar::hourly_warn);
        assert!(c.shown && !c.known && !c.warn_high);
    }
}
