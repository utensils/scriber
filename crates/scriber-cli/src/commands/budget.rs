use anyhow::{Result, bail};
use chrono::{Datelike, Local, NaiveTime, TimeZone, Timelike, Utc};

use crate::cli::ResolvedFilter;
use crate::ui::{self, Col, SmartCell, SmartTable, Style};
use scriber::providers::enabled_default;
use scriber::time_utils::local_day_start_ms;

pub fn run(monthly: f64, project: Option<&str>, json: bool, filter: &ResolvedFilter) -> Result<()> {
    if !monthly.is_finite() || monthly <= 0.0 {
        bail!("--budget must be greater than 0 (and finite)");
    }
    let providers = enabled_default()?;
    let idx = crate::commands::open_fresh_index(&providers)?;

    let today = Local::now().date_naive();
    let default_start = today
        .with_day(1)
        .expect("every calendar month has a first day");
    let mut scoped = filter.clone();
    let period_start = scoped.since_ms.map(date_from_ms).unwrap_or(default_start);
    if scoped.since_ms.is_none() {
        scoped.since_ms = Some(local_day_start_ms(period_start));
    }
    let period_end = scoped.until_ms.map(date_from_ms).unwrap_or(today);
    let days_elapsed = (period_end - period_start).num_days().max(0) + 1;
    let days_in_month = days_in_month(period_end.year(), period_end.month()) as i64;
    let days_left = (days_in_month - days_elapsed).max(0);

    let totals = idx.query_spend_totals(project, &scoped)?;
    let spent = totals.total_cost;
    let projected = if days_elapsed > 0 {
        spent / days_elapsed as f64 * days_in_month as f64
    } else {
        spent
    };
    let remaining = monthly - spent;
    let pct = spent / monthly * 100.0;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "monthly_budget_usd": monthly,
                "period_start": period_start.to_string(),
                "period_end": period_end.to_string(),
                "days_elapsed": days_elapsed,
                "days_in_month": days_in_month,
                "spent_usd": spent,
                "remaining_usd": remaining,
                "used_percent": pct,
                "projected_month_end_usd": projected,
                "projected_over_budget_usd": (projected - monthly).max(0.0),
                "sessions": totals.total_sessions,
            }))?
        );
        return Ok(());
    }

    let expected_to_date = if days_in_month > 0 {
        monthly * (days_elapsed as f64 / days_in_month as f64).min(1.0)
    } else {
        monthly
    };
    let elapsed_pct = if days_in_month > 0 {
        (days_elapsed as f64 / days_in_month as f64 * 100.0).min(100.0)
    } else {
        100.0
    };

    let (verdict, bar_style, pct_style) = if pct >= 100.0 {
        (ui::bad_bold("OVER BUDGET"), Style::Bad, Style::BadBold)
    } else if pct >= 80.0 || projected > monthly {
        (ui::warn_bold("WATCH"), Style::Warn, Style::WarnBold)
    } else {
        (ui::good_bold("ON TRACK"), Style::Good, Style::GoodBold)
    };

    let sess_n = totals.total_sessions as u64;
    let period_label = if period_start.day() == 1
        && period_start.year() == period_end.year()
        && period_start.month() == period_end.month()
    {
        format!(
            "{} · day {days_elapsed}/{days_in_month} ({elapsed_pct:.0}% elapsed · {days_left}d left) · {} {}",
            period_start.format("%B %Y"),
            ui::fmt_count(sess_n),
            ui::plural(sess_n, "session", "sessions"),
        )
    } else {
        format!(
            "{period_start} → {period_end} ({days_elapsed}d) · {} {}",
            ui::fmt_count(sess_n),
            ui::plural(sess_n, "session", "sessions"),
        )
    };

    println!("{}  {verdict}", ui::section_title("Monthly Budget"));
    ui::print_note_wrapped(&period_label);

    let pace_label = if pct >= 200.0 {
        format!("{:.0}× monthly budget", spent / monthly)
    } else {
        format!("{} of monthly budget", ui::fmt_percent(pct))
    };
    let styled_pace = match pct_style {
        Style::BadBold => ui::bad_bold(&pace_label),
        Style::WarnBold => ui::warn_bold(&pace_label),
        _ => ui::good_bold(&pace_label),
    };
    if ui::is_piped() {
        println!("{styled_pace}");
    } else {
        let bar = ui::progress_bar(pct / 100.0, 24, bar_style);
        println!("{bar}  {styled_pace}");
    }
    println!();

    let proj_cell = if projected > monthly {
        SmartCell::styled(ui::fmt_cost(projected), Style::BadBold)
    } else if projected > monthly * 0.9 {
        SmartCell::styled(ui::fmt_cost(projected), Style::WarnBold)
    } else {
        SmartCell::cost(projected)
    };

    let mut table = SmartTable::new(vec![
        Col::fixed_right("Budget"),
        Col::fixed_right("Expected").priority(1),
        Col::fixed_right("Spent"),
        Col::fixed_right("Remaining"),
        Col::fixed_right("Projected"),
    ]);
    let spent_cell = SmartCell::styled(ui::fmt_cost(spent), pct_style);
    table.add_row(vec![
        SmartCell::plain(ui::fmt_cost(monthly)),
        SmartCell::dim(ui::fmt_cost(expected_to_date)),
        spent_cell,
        SmartCell::cost_signed(remaining),
        proj_cell,
    ]);
    println!("{table}");
    Ok(())
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1).unwrap();
    let last = next - chrono::Duration::days(1);
    last.day()
}

fn date_from_ms(ms: i64) -> chrono::NaiveDate {
    let utc = Utc
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Utc::now);
    let time = utc.time();
    if time == NaiveTime::from_hms_opt(0, 0, 0).unwrap()
        || (time.hour(), time.minute(), time.second(), time.nanosecond())
            == (23, 59, 59, 999_000_000)
    {
        return utc.date_naive();
    }

    Local
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Local::now)
        .date_naive()
}
