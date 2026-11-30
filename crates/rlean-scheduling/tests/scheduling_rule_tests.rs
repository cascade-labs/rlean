use chrono::{NaiveDate, Weekday};
use rlean_core::{Market, MarketHoursDatabase, Symbol, TimeSpan};
use rlean_scheduling::date_rules::{DateRule, DateRules};
use rlean_scheduling::time_rules::{TimeRule, TimeRules};

fn date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).unwrap()
}

#[test]
fn date_rules_weekdays_month_boundaries_and_on_dates_match_lean_basics() {
    // Mirrors LEAN DateRulesTests for no-symbol calendar rules.
    assert!(DateRules::every_day().applies_on(date(2024, 1, 6)));
    assert!(!DateRules::every_week_day().applies_on(date(2024, 1, 6)));
    assert!(DateRules::every_week_day().applies_on(date(2024, 1, 8)));
    assert!(DateRules::every(vec![Weekday::Mon]).applies_on(date(2024, 1, 8)));
    assert!(!DateRules::every(vec![Weekday::Mon]).applies_on(date(2024, 1, 9)));
    assert!(DateRules::month_start().applies_on(date(2024, 1, 1)));
    assert!(DateRules::month_end().applies_on(date(2024, 1, 31)));
    assert!(DateRules::on(vec![date(2024, 2, 29)]).applies_on(date(2024, 2, 29)));
}

#[test]
fn date_rule_offsets_match_lean_month_start_and_end_offsets() {
    assert!(DateRule::MonthStart { days_offset: 5 }.applies_on(date(2024, 1, 6)));
    assert!(!DateRule::MonthStart { days_offset: 5 }.applies_on(date(2024, 1, 5)));
    assert!(DateRule::MonthEnd { days_offset: -2 }.applies_on(date(2024, 1, 29)));
    assert!(!DateRule::MonthEnd { days_offset: -2 }.applies_on(date(2024, 1, 30)));
}

#[test]
fn week_end_without_symbol_is_friday_minus_calendar_offset_like_lean() {
    let database = MarketHoursDatabase::global();
    let friday = DateRules::week_end(None, 0);
    let thursday = DateRules::week_end(None, 1);
    let prior_saturday = DateRules::week_end(None, 6);

    assert!(friday.applies_on_with_market_hours(date(2025, 7, 4), database.as_ref()));
    assert!(!friday.applies_on_with_market_hours(date(2025, 7, 3), database.as_ref()));
    assert!(thursday.applies_on_with_market_hours(date(2025, 7, 3), database.as_ref()));
    assert!(prior_saturday.applies_on_with_market_hours(date(2025, 7, 5), database.as_ref()));
}

#[test]
fn symbol_week_end_uses_last_tradable_day_and_trading_day_offsets() {
    let database = MarketHoursDatabase::global();
    let spy = Symbol::create_equity("SPY", &Market::usa());
    let week_end = DateRules::week_end(Some(spy.clone()), 0);
    let one_trading_day_before = DateRules::week_end(Some(spy), 1);

    // Friday 2025-07-04 is a US market holiday, so LEAN WeekEnd(SPY) is
    // Thursday. The one-trading-day offset is Wednesday, not Tuesday/Friday.
    assert!(week_end.applies_on_with_market_hours(date(2025, 7, 3), database.as_ref()));
    assert!(!week_end.applies_on_with_market_hours(date(2025, 7, 4), database.as_ref()));
    assert!(
        one_trading_day_before.applies_on_with_market_hours(date(2025, 7, 2), database.as_ref())
    );
}

#[test]
fn schedule_manager_fires_symbol_week_end_on_holiday_shortened_week() {
    let spy = Symbol::create_equity("SPY", &Market::usa());
    let manager = rlean_scheduling::ScheduleManager::new();
    manager.add(
        "weekly-train",
        DateRules::week_end(Some(spy), 0),
        TimeRules::at(12, 0),
        || Ok(()),
    );

    let before = chrono::DateTime::parse_from_rfc3339("2025-07-02T23:59:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        .into();
    let through = chrono::DateTime::parse_from_rfc3339("2025-07-04T23:59:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        .into();
    manager.skip_until(before);
    let events = manager.due_events(through, MarketHoursDatabase::global().as_ref());

    assert_eq!(events.len(), 1);
    let expected = chrono::DateTime::parse_from_rfc3339("2025-07-03T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        .into();
    assert_eq!(events[0].trigger_time, expected);
}

#[test]
fn time_rules_construct_expected_offsets() {
    // Mirrors LEAN TimeRulesTests for At/Every/market-offset construction.
    match TimeRules::at(9, 31) {
        TimeRule::At { hour, minute } => assert_eq!((hour, minute), (9, 31)),
        _ => panic!("expected At rule"),
    }
    match TimeRules::after_market_open(15) {
        TimeRule::AfterMarketOpen { minutes_after_open } => {
            assert_eq!(minutes_after_open, 15)
        }
        _ => panic!("expected AfterMarketOpen rule"),
    }
    let spy = Symbol::create_equity("SPY", &Market::usa());
    match TimeRules::before_market_close(spy.clone(), 10) {
        TimeRule::BeforeMarketClose {
            symbol,
            minutes_before_close,
            extended_market_close,
        } => {
            assert_eq!(symbol, spy);
            assert_eq!(minutes_before_close, 10);
            assert!(!extended_market_close);
        }
        _ => panic!("expected BeforeMarketClose rule"),
    }
    match TimeRules::every(30) {
        TimeRule::Every(span) => assert_eq!(span, TimeSpan::from_mins(30)),
        _ => panic!("expected Every rule"),
    }
}

#[test]
fn before_market_close_uses_exchange_calendar_and_early_close() {
    use std::sync::{Arc, Mutex};

    let spy = Symbol::create_equity("SPY", &Market::usa());
    let fired = Arc::new(Mutex::new(0usize));
    let count = fired.clone();
    let manager = rlean_scheduling::ScheduleManager::new();
    manager.add(
        "rebalance",
        DateRule::EveryDay,
        TimeRules::before_market_close(spy, 15),
        move || {
            *count.lock().unwrap() += 1;
            Ok(())
        },
    );

    // 2025-07-03 is a 13:00 America/New_York close, so the event is 16:45 UTC.
    let start = chrono::DateTime::parse_from_rfc3339("2025-07-03T16:44:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        .into();
    let due = chrono::DateTime::parse_from_rfc3339("2025-07-03T16:45:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        .into();
    manager.skip_until(start);
    let events = manager.due_events(due, MarketHoursDatabase::global().as_ref());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].trigger_time, due);
    (events[0].callback.lock())().unwrap();
    assert_eq!(*fired.lock().unwrap(), 1);
}

#[test]
fn after_market_open_for_symbol_uses_exchange_timezone() {
    let spy = Symbol::create_equity("SPY", &Market::usa());
    let manager = rlean_scheduling::ScheduleManager::new();
    manager.add(
        "open-catchup",
        DateRule::EveryDay,
        TimeRules::after_market_open_for_symbol(spy, 1),
        || Ok(()),
    );
    // Monday, October 5, 2026: 09:31 New York is 13:31 UTC.
    let before = chrono::DateTime::parse_from_rfc3339("2026-10-05T13:30:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        .into();
    let at_open = chrono::DateTime::parse_from_rfc3339("2026-10-05T13:31:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
        .into();
    manager.skip_until(before);
    let events = manager.due_events(at_open, MarketHoursDatabase::global().as_ref());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].trigger_time, at_open);
}

#[test]
fn time_rules_every_rejects_non_positive_intervals_like_lean() {
    // Mirrors LEAN TimeRulesTests: Every throws for zero or negative intervals.
    assert!(std::panic::catch_unwind(|| TimeRules::every(0)).is_err());
    assert!(std::panic::catch_unwind(|| TimeRules::every(-1)).is_err());
}
