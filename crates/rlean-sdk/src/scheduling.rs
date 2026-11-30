use crate::universe::{DateRule, DateRuleHandle, TimeRule, TimeRuleHandle};
use rlean_algorithm::lifecycle::{AlgorithmRuntimeServices, ScheduledEventRegistrationRequest};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static NEXT_EVENT_ID: AtomicU64 = AtomicU64::new(1);

/// LEAN's Schedule.On returns the event so Schedule.Remove can cancel it.
#[derive(Clone)]
#[cfg_attr(feature = "python", pyo3::pyclass(name = "ScheduledEvent"))]
pub struct ScheduledEventHandle {
    pub name: String,
    key: String,
}

#[cfg(feature = "python")]
#[pyo3::pymethods]
impl ScheduledEventHandle {
    #[getter]
    fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Clone)]
#[cfg_attr(feature = "python", pyo3::pyclass(name = "ScheduleManager"))]
pub struct ScheduleManagerHandle {
    runtime_services: Arc<dyn AlgorithmRuntimeServices>,
}

impl ScheduleManagerHandle {
    pub fn new(runtime_services: Arc<dyn AlgorithmRuntimeServices>) -> Self {
        Self { runtime_services }
    }

    pub fn on(
        &self,
        name: impl Into<String>,
        date_rule: DateRuleHandle,
        time_rule: TimeRuleHandle,
        callback: impl FnMut() -> Result<(), String> + Send + 'static,
    ) -> ScheduledEventHandle {
        let name = name.into();
        let key = format!("{name}#{}", NEXT_EVENT_ID.fetch_add(1, Ordering::Relaxed));
        self.runtime_services
            .register_scheduled_event(ScheduledEventRegistrationRequest {
                name: key.clone(),
                date_rule: convert_date_rule(date_rule.kind),
                time_rule: convert_time_rule(time_rule.kind),
                callback: Box::new(callback),
            });
        ScheduledEventHandle { name, key }
    }

    pub fn remove(&self, event: &ScheduledEventHandle) {
        self.runtime_services.remove_scheduled_event(&event.key);
    }
}

fn convert_date_rule(rule: DateRule) -> rlean_scheduling::DateRule {
    match rule {
        DateRule::EveryDay => rlean_scheduling::DateRule::EveryDay,
        DateRule::WeekStart => rlean_scheduling::DateRule::Every(vec![chrono::Weekday::Mon]),
        DateRule::WeekEnd {
            symbol,
            days_offset,
        } => rlean_scheduling::DateRule::WeekEnd {
            symbol,
            days_offset,
        },
    }
}

fn convert_time_rule(rule: TimeRule) -> rlean_scheduling::TimeRule {
    match rule {
        TimeRule::At { hour, minute } => rlean_scheduling::TimeRule::At { hour, minute },
        TimeRule::AfterMarketOpen { minutes_after_open } => {
            rlean_scheduling::TimeRule::AfterMarketOpen { minutes_after_open }
        }
        TimeRule::AfterMarketOpenForSymbol {
            symbol,
            minutes_after_open,
        } => rlean_scheduling::TimeRule::AfterMarketOpenForSymbol {
            symbol,
            minutes_after_open,
        },
        TimeRule::BeforeMarketClose {
            symbol,
            minutes_before_close,
            extended_market_close,
        } => rlean_scheduling::TimeRule::BeforeMarketClose {
            symbol,
            minutes_before_close,
            extended_market_close,
        },
        TimeRule::EveryResolution => rlean_scheduling::TimeRule::EveryResolution,
    }
}

#[cfg(feature = "python")]
#[pyo3::pymethods]
impl ScheduleManagerHandle {
    #[pyo3(name = "on")]
    fn py_on(
        &self,
        date_rule: DateRuleHandle,
        time_rule: TimeRuleHandle,
        callback: pyo3::Py<pyo3::PyAny>,
    ) -> ScheduledEventHandle {
        use pyo3::types::PyAnyMethods;
        let name = PythonCallbackName::from_callback(&callback);
        self.on(name, date_rule, time_rule, move || {
            pyo3::Python::attach(|py| callback.bind(py).call0().map(|_| ()))
                .map_err(|error| error.to_string())
        })
    }

    #[pyo3(name = "remove")]
    fn py_remove(&self, event: &ScheduledEventHandle) {
        self.remove(event);
    }
}

#[cfg(feature = "python")]
struct PythonCallbackName;

#[cfg(feature = "python")]
impl PythonCallbackName {
    fn from_callback(callback: &pyo3::Py<pyo3::PyAny>) -> String {
        use pyo3::types::PyAnyMethods;
        pyo3::Python::attach(|py| {
            callback
                .bind(py)
                .getattr("__qualname__")
                .and_then(|value| value.extract::<String>())
                .unwrap_or_else(|_| "ScheduledEvent".to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rlean_algorithm::lifecycle::{
        AlgorithmHistoryService, NullHistoryService, RegisteredIndicatorRegistry,
    };
    use rlean_core::{DateTime, Market, MarketHoursDatabase, Symbol};
    use std::collections::HashMap;
    use std::sync::{Mutex, RwLock};

    struct Runtime(Arc<rlean_scheduling::ScheduleManager>);
    impl AlgorithmRuntimeServices for Runtime {
        fn history_service(&self) -> Arc<dyn AlgorithmHistoryService> {
            Arc::new(NullHistoryService)
        }
        fn runtime_parameters(&self) -> Arc<RwLock<HashMap<String, String>>> {
            Arc::new(RwLock::new(HashMap::new()))
        }
        fn registered_indicators(&self) -> RegisteredIndicatorRegistry {
            Arc::new(Mutex::new(HashMap::new()))
        }
        fn register_scheduled_event(&self, event: ScheduledEventRegistrationRequest) {
            self.0
                .add(event.name, event.date_rule, event.time_rule, event.callback);
        }
        fn remove_scheduled_event(&self, name: &str) {
            self.0.remove(name);
        }
    }

    #[test]
    fn event_handle_removes_only_that_event_and_stops_future_callbacks() {
        let manager = Arc::new(rlean_scheduling::ScheduleManager::new());
        let start = DateTime::from(
            chrono::NaiveDate::from_ymd_opt(2026, 11, 4)
                .unwrap()
                .and_hms_opt(14, 30, 0)
                .unwrap(),
        );
        manager.skip_until(start);
        let schedule = ScheduleManagerHandle::new(Arc::new(Runtime(manager.clone())));
        let dates = DateRuleHandle::new(DateRule::EveryDay);
        let times = TimeRuleHandle::new(TimeRule::AfterMarketOpenForSymbol {
            symbol: Symbol::create_equity("SPY", &Market::usa()),
            minutes_after_open: 1,
        });
        let count = Arc::new(AtomicU64::new(0));
        let first_count = count.clone();
        let first = schedule.on("startup", dates.clone(), times.clone(), move || {
            first_count.fetch_add(100, Ordering::Relaxed);
            Ok(())
        });
        let second_count = count.clone();
        let second = schedule.on("startup", dates, times, move || {
            second_count.fetch_add(1, Ordering::Relaxed);
            Ok(())
        });
        schedule.remove(&first);
        let database = MarketHoursDatabase::from_builtin_defaults();
        let due = manager.due_events(start + rlean_core::TimeSpan::from_mins(2), &database);
        assert_eq!(due.len(), 1);
        for event in due {
            (event.callback.lock())().unwrap();
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
        schedule.remove(&second);
        let tomorrow =
            start + rlean_core::TimeSpan::from_hours(24) + rlean_core::TimeSpan::from_mins(2);
        assert!(manager.due_events(tomorrow, &database).is_empty());
    }
}
