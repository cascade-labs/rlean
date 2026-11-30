use crate::insight::{reserve_insight_ids_through, Insight};
use rlean_core::{DateTime, Symbol};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Max number of closed (scored) insights retained for `get_insights` history.
/// Bounds memory while covering well beyond any realistic source-IC lookback.
const MAX_CLOSED_HISTORY: usize = 50_000;

/// Maintains a set of active insights, indexed by symbol.
#[derive(Debug, Clone)]
pub struct InsightCollection {
    /// keyed by symbol.id.sid; BTreeMap (not HashMap) so every iteration order is
    /// deterministic (sorted by sid) — HashMap's per-process RandomState reordered
    /// insight delivery to the PCM / framework scoring, causing run-to-run numeric
    /// drift in backtests.
    insights: BTreeMap<u64, Vec<Insight>>,
    /// Closed insights retained with their final scores (FIFO-pruned history).
    closed: Vec<Insight>,
    closed_version: usize,
    total_count: usize,
}

/// Stable serializable representation of an [`InsightCollection`].
///
/// The collection keeps its runtime index private so active-insight ordering
/// stays deterministic, while live runners can still persist and hydrate the
/// framework's alpha state across restarts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsightCollectionSnapshot {
    pub active: Vec<Insight>,
    pub closed: Vec<Insight>,
    pub total_count: usize,
}

/// Cheap observer payload for exposing the active insight set on the hot path.
///
/// Unlike [`InsightCollectionSnapshot`], this intentionally excludes retained
/// closed history. Callers that need an owned, serializable full state should use
/// [`InsightCollection::snapshot`] instead.
#[derive(Debug, Clone)]
pub struct ActiveInsightSnapshot {
    pub active: Arc<[Insight]>,
    pub closed: Arc<[Insight]>,
    pub closed_version: usize,
    pub total_count: usize,
}

impl InsightCollection {
    pub fn new() -> Self {
        Self {
            insights: BTreeMap::new(),
            closed: Vec::new(),
            closed_version: 0,
            total_count: 0,
        }
    }

    /// Update direction/magnitude scores of all active insights from current prices.
    /// `prices` is keyed by `Symbol.sid()` to avoid per-slice ticker allocation.
    pub fn score_active(&mut self, prices: &HashMap<u64, Decimal>, utc_now: DateTime) {
        for v in self.insights.values_mut() {
            for insight in v.iter_mut() {
                if insight.is_active(utc_now) {
                    if let Some(price) = prices.get(&insight.symbol.id.sid) {
                        if insight.reference_value.is_none() {
                            insight.reference_value = Some(*price);
                        }
                        insight.update_score(*price);
                    }
                }
            }
        }
    }

    /// All insights (active + retained closed history), for `GetInsights`.
    pub fn get_insights(&self) -> Vec<Insight> {
        let mut out: Vec<Insight> = self.insights.values().flatten().cloned().collect();
        out.extend(self.closed.iter().cloned());
        out
    }

    pub fn closed_insights(&self) -> Vec<Insight> {
        self.closed.clone()
    }

    pub fn snapshot(&self) -> InsightCollectionSnapshot {
        InsightCollectionSnapshot {
            active: self.insights.values().flatten().cloned().collect(),
            closed: self.closed.clone(),
            total_count: self.total_count,
        }
    }

    pub fn active_snapshot(&self) -> ActiveInsightSnapshot {
        ActiveInsightSnapshot {
            active: self.insights.values().flatten().cloned().collect(),
            closed: self.closed.iter().cloned().collect(),
            closed_version: self.closed_version,
            total_count: self.total_count,
        }
    }

    pub fn active_snapshot_reusing_closed(
        &self,
        cached_closed_version: Option<usize>,
        cached_closed: Option<Arc<[Insight]>>,
    ) -> ActiveInsightSnapshot {
        let closed = if cached_closed_version == Some(self.closed_version) {
            cached_closed.unwrap_or_else(|| Arc::from([]))
        } else {
            self.closed.iter().cloned().collect()
        };
        ActiveInsightSnapshot {
            active: self.insights.values().flatten().cloned().collect(),
            closed,
            closed_version: self.closed_version,
            total_count: self.total_count,
        }
    }

    pub fn from_snapshot(snapshot: InsightCollectionSnapshot) -> Self {
        if let Some(max_id) = snapshot
            .active
            .iter()
            .chain(snapshot.closed.iter())
            .map(|insight| insight.id)
            .max()
        {
            reserve_insight_ids_through(max_id);
        }
        let mut insights: BTreeMap<u64, Vec<Insight>> = BTreeMap::new();
        for insight in snapshot.active {
            insights
                .entry(insight.symbol.id.sid)
                .or_default()
                .push(insight);
        }
        let mut closed = snapshot.closed;
        if closed.len() > MAX_CLOSED_HISTORY {
            let overflow = closed.len() - MAX_CLOSED_HISTORY;
            closed.drain(0..overflow);
        }
        Self {
            insights,
            closed,
            closed_version: 0,
            total_count: snapshot.total_count,
        }
    }

    pub fn add(&mut self, insight: Insight) {
        self.total_count += 1;
        self.insights
            .entry(insight.symbol.id.sid)
            .or_default()
            .push(insight);
    }

    pub fn add_range(&mut self, insights: Vec<Insight>) {
        for i in insights {
            self.add(i);
        }
    }

    pub fn get_active(&self, utc_now: DateTime) -> Vec<&Insight> {
        self.insights
            .values()
            .flatten()
            .filter(|i| i.is_active(utc_now))
            .collect()
    }

    pub fn iter_active(&self, utc_now: DateTime) -> impl Iterator<Item = &Insight> {
        self.insights
            .values()
            .flatten()
            .filter(move |i| i.is_active(utc_now))
    }

    pub fn iter_closed(&self) -> impl Iterator<Item = &Insight> {
        self.closed.iter()
    }

    pub fn active_insights(&self, utc_now: DateTime) -> Vec<Insight> {
        self.get_active(utc_now).into_iter().cloned().collect()
    }

    pub fn latest_active_per_symbol(&self, utc_now: DateTime) -> Vec<Insight> {
        self.insights
            .values()
            .filter_map(|symbol_insights| {
                symbol_insights
                    .iter()
                    .filter(|i| i.is_active(utc_now))
                    // Several insights can be emitted for the same symbol on
                    // one Slice. GeneratedTimeUtc is then identical, so the
                    // monotonic Insight id is the deterministic emission-order
                    // tie-breaker. This is important for Flat -> Up re-entry
                    // sequences used by UW strategies.
                    .max_by_key(|i| (i.generated_time_utc.0, i.id))
                    .cloned()
            })
            .collect()
    }

    pub fn active_count(&self, utc_now: DateTime) -> usize {
        self.insights
            .values()
            .flatten()
            .filter(|insight| insight.is_active(utc_now))
            .count()
    }

    pub fn latest_active_symbol_count(&self, utc_now: DateTime) -> usize {
        self.insights
            .values()
            .filter(|symbol_insights| {
                symbol_insights
                    .iter()
                    .any(|insight| insight.is_active(utc_now))
            })
            .count()
    }

    pub fn active(&self, utc_now: DateTime) -> Vec<Insight> {
        self.insights
            .values()
            .flat_map(|symbol_insights| {
                symbol_insights
                    .iter()
                    .filter(move |i| i.is_active(utc_now))
                    .cloned()
            })
            .collect()
    }

    pub fn remove_expired(&mut self, utc_now: DateTime) -> Vec<Insight> {
        let mut expired = Vec::new();
        for v in self.insights.values_mut() {
            let mut i = 0;
            while i < v.len() {
                if v[i].is_expired(utc_now) {
                    let mut closed = v.remove(i);
                    closed.finalize_score();
                    self.closed.push(closed.clone());
                    expired.push(closed);
                } else {
                    i += 1;
                }
            }
        }
        self.insights.retain(|_, v| !v.is_empty());
        // Bound retained history (FIFO).
        if self.closed.len() > MAX_CLOSED_HISTORY {
            let overflow = self.closed.len() - MAX_CLOSED_HISTORY;
            self.closed.drain(0..overflow);
        }
        if !expired.is_empty() {
            self.closed_version += 1;
        }
        expired
    }

    /// Close (finalize + retain in scored history) and remove ONLY the active insights for
    /// `symbol` emitted by `source_model`. Used for Flat insights: one alpha's Flat must not
    /// destroy another alpha's still-active insight on the same symbol, and the closed insight
    /// must be scored (mirrors `remove_expired`'s finalize+retain) so per-alpha IC is a property
    /// of that alpha alone — independent of which other alphas (or PCM) are running.
    pub fn close_source_symbol(
        &mut self,
        symbol: &Symbol,
        source_model: &str,
        utc_now: DateTime,
    ) -> Vec<Insight> {
        let mut closed_out = Vec::new();
        if let Some(v) = self.insights.get_mut(&symbol.id.sid) {
            let mut i = 0;
            while i < v.len() {
                if v[i].source_model.as_ref() == source_model {
                    let mut closed = v.remove(i);
                    if closed.close_time_utc > utc_now {
                        closed.close_time_utc = utc_now;
                    }
                    closed.finalize_score();
                    self.closed.push(closed.clone());
                    closed_out.push(closed);
                } else {
                    i += 1;
                }
            }
        }
        self.insights.retain(|_, v| !v.is_empty());
        if self.closed.len() > MAX_CLOSED_HISTORY {
            let overflow = self.closed.len() - MAX_CLOSED_HISTORY;
            self.closed.drain(0..overflow);
        }
        if !closed_out.is_empty() {
            self.closed_version += 1;
        }
        closed_out
    }

    pub fn has_active(&self, symbol: &Symbol, utc_now: DateTime) -> bool {
        self.insights
            .get(&symbol.id.sid)
            .map(|v| v.iter().any(|i| i.is_active(utc_now)))
            .unwrap_or(false)
    }

    pub fn expire(&mut self, symbols: &[Symbol], utc_now: DateTime) -> Vec<Insight> {
        let mut expired = Vec::new();
        // Match C# LEAN `Insight.Expire`: only active insights are mutated
        // (`if (IsActive(utcTime)) { CloseTimeUtc = utcTime - 1s; ... }`).
        // Already-expired insights stay untouched and are not returned, so
        // framework cancel does not emit duplicate Cancelled events or force
        // a rebalance when nothing active was canceled.
        let close_time = utc_now - rlean_core::TimeSpan::ONE_SECOND;
        for symbol in symbols {
            if let Some(symbol_insights) = self.insights.get_mut(&symbol.id.sid) {
                for insight in symbol_insights.iter_mut() {
                    if !insight.is_active(utc_now) {
                        continue;
                    }
                    insight.close_time_utc = close_time;
                    insight.period = insight.close_time_utc - insight.generated_time_utc;
                    expired.push(insight.clone());
                }
            }
        }
        expired
    }

    /// Remove all insights for the given symbols (e.g. universe removal, risk cancellation),
    /// finalizing each and retaining it in the scored-history `closed` set so it is still
    /// available for analytics — same finalize+retain contract as `remove_expired`, so insights
    /// cut short by a security leaving the universe are not silently dropped from per-alpha IC.
    /// The caller is responsible for passing the returned insights to the analytics tracker.
    pub fn clear_symbols(&mut self, symbols: &[Symbol]) -> Vec<Insight> {
        let mut removed = Vec::new();
        for symbol in symbols {
            if let Some(mut insights) = self.insights.remove(&symbol.id.sid) {
                for insight in insights.iter_mut() {
                    insight.finalize_score();
                    self.closed.push(insight.clone());
                }
                removed.append(&mut insights);
            }
        }
        if self.closed.len() > MAX_CLOSED_HISTORY {
            let overflow = self.closed.len() - MAX_CLOSED_HISTORY;
            self.closed.drain(0..overflow);
        }
        if !removed.is_empty() {
            self.closed_version += 1;
        }
        removed
    }

    pub fn for_symbol(&self, symbol: &Symbol) -> Vec<&Insight> {
        self.insights
            .get(&symbol.id.sid)
            .map(|v| v.iter().collect())
            .unwrap_or_default()
    }

    pub fn latest_for_symbol(&self, symbol: &Symbol) -> Option<&Insight> {
        self.insights.get(&symbol.id.sid)?.last()
    }

    pub fn len(&self) -> usize {
        self.insights.values().map(|v| v.len()).sum()
    }

    pub fn total_count(&self) -> usize {
        self.total_count
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&mut self) {
        self.insights.clear();
    }
}

impl Default for InsightCollection {
    fn default() -> Self {
        Self::new()
    }
}
