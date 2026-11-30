use chrono::{Datelike, Duration, NaiveDate};
use rlean_core::{MarketHoursDatabase, Symbol};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DateRule {
    EveryDay,
    EveryWeekDay,
    Every(Vec<chrono::Weekday>),
    /// LEAN `DateRules.WeekEnd`: Friday minus `days_offset` when no symbol is
    /// supplied, or the last tradable date of the symbol's week minus an
    /// offset measured in tradable days.
    WeekEnd {
        symbol: Option<Symbol>,
        days_offset: u8,
    },
    MonthStart {
        days_offset: i64,
    },
    MonthEnd {
        days_offset: i64,
    },
    On(Vec<NaiveDate>),
}

pub struct DateRules;

impl DateRules {
    pub fn every_day() -> DateRule {
        DateRule::EveryDay
    }
    pub fn every_week_day() -> DateRule {
        DateRule::EveryWeekDay
    }
    pub fn every(weekdays: Vec<chrono::Weekday>) -> DateRule {
        DateRule::Every(weekdays)
    }
    pub fn month_start() -> DateRule {
        DateRule::MonthStart { days_offset: 0 }
    }
    pub fn month_end() -> DateRule {
        DateRule::MonthEnd { days_offset: 0 }
    }
    pub fn on(dates: Vec<NaiveDate>) -> DateRule {
        DateRule::On(dates)
    }

    pub fn week_end(symbol: Option<Symbol>, days_offset: u8) -> DateRule {
        DateRule::WeekEnd {
            symbol,
            days_offset,
        }
    }
}

impl DateRule {
    pub fn applies_on(&self, date: NaiveDate) -> bool {
        match self {
            DateRule::EveryDay => true,
            DateRule::EveryWeekDay => {
                !matches!(date.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
            }
            DateRule::Every(days) => days.contains(&date.weekday()),
            // Symbol-aware rules require the market-hours database and are
            // evaluated by `applies_on_with_market_hours` in ScheduleManager.
            DateRule::WeekEnd {
                symbol: Some(_), ..
            } => false,
            DateRule::WeekEnd {
                symbol: None,
                days_offset,
            } => calendar_week_end(date, *days_offset),
            DateRule::MonthStart { days_offset } => date.day() as i64 == 1 + days_offset,
            DateRule::MonthEnd { days_offset } => {
                let next_month = if date.month() == 12 {
                    NaiveDate::from_ymd_opt(date.year() + 1, 1, 1)
                } else {
                    NaiveDate::from_ymd_opt(date.year(), date.month() + 1, 1)
                };
                next_month
                    .map(|nm| {
                        let last = nm - chrono::Duration::days(1);
                        let target = last - chrono::Duration::days((-*days_offset) as u64 as i64);
                        date == target
                    })
                    .unwrap_or(false)
            }
            DateRule::On(dates) => dates.contains(&date),
        }
    }

    pub fn applies_on_with_market_hours(
        &self,
        date: NaiveDate,
        market_hours_database: &MarketHoursDatabase,
    ) -> bool {
        match self {
            DateRule::WeekEnd {
                symbol: Some(symbol),
                days_offset,
            } => symbol_week_end(date, symbol, *days_offset, market_hours_database),
            _ => self.applies_on(date),
        }
    }
}

fn sunday_start(date: NaiveDate) -> NaiveDate {
    date - Duration::days(i64::from(date.weekday().num_days_from_sunday()))
}

/// LEAN's symbol-less WeekEnd is based on Friday, even though its internal
/// fallback exchange calendar is always open.
fn calendar_week_end(date: NaiveDate, days_offset: u8) -> bool {
    let target_day_from_sunday = (5_i64 - i64::from(days_offset)).rem_euclid(7) as u32;
    date.weekday().num_days_from_sunday() == target_day_from_sunday
}

fn symbol_week_end(
    date: NaiveDate,
    symbol: &Symbol,
    days_offset: u8,
    market_hours_database: &MarketHoursDatabase,
) -> bool {
    let exchange_hours = market_hours_database.exchange_hours(symbol);
    let open_weekdays = exchange_hours
        .schedule
        .iter()
        .enumerate()
        .filter_map(|(day, schedule)| schedule.is_open().then_some(day as i64))
        .collect::<Vec<_>>();
    if open_weekdays.is_empty() || usize::from(days_offset) >= open_weekdays.len() {
        return false;
    }

    let week_start = sunday_start(date);
    let boundary = week_start + Duration::days(open_weekdays[0]);
    let mut scheduled = week_start + Duration::days(*open_weekdays.last().unwrap());

    // LEAN GetScheduledDay searches backward when the nominal week-end is a
    // holiday, then applies offsets in tradable days.
    for step in 0..=usize::from(days_offset) {
        while exchange_hours.session_bounds(scheduled).is_none() {
            let Some(previous) = scheduled.pred_opt() else {
                return false;
            };
            scheduled = previous;
        }
        if step < usize::from(days_offset) {
            let Some(previous) = scheduled.pred_opt() else {
                return false;
            };
            scheduled = previous;
        }
    }

    // Match LEAN's weekly boundary clamp for holiday-shortened weeks.
    if scheduled < boundary {
        scheduled = boundary;
        while exchange_hours.session_bounds(scheduled).is_none() {
            let Some(next) = scheduled.succ_opt() else {
                return false;
            };
            scheduled = next;
        }
    }
    date == scheduled
}
