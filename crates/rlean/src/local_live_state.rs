//! Per-deployment live restart state when no Verglas catalog is configured.
//! The directory is already a durable Docker bind mount owned by the host.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rlean_engine::live::catalog_state::{
    account_state_from_checkpoint, parse_checkpoint_json, LiveInsightSnapshot, LiveRestoreState,
};
use rlean_engine::BacktestStreamUpdate;
use rlean_orders::OrderEvent;
use rlean_statistics::Trade;
use serde::{Deserialize, Serialize};

const SCHEMA_VERSION: u32 = 1;

#[derive(Default, Serialize, Deserialize)]
struct LocalSnapshot {
    schema_version: u32,
    checkpoint_json: Option<String>,
    insight_state_json: Option<String>,
    order_events: Vec<OrderEvent>,
    trades: Vec<Trade>,
}

pub(crate) struct LocalLiveState {
    path: PathBuf,
    snapshot: LocalSnapshot,
}

impl LocalLiveState {
    pub(crate) fn open(deployment_dir: &Path) -> Result<Self> {
        let path = deployment_dir.join("live-state.json");
        let snapshot = if path.is_file() {
            let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
            let snapshot: LocalSnapshot = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", path.display()))?;
            if snapshot.schema_version != SCHEMA_VERSION {
                anyhow::bail!("unsupported local live-state schema version");
            }
            snapshot
        } else {
            LocalSnapshot {
                schema_version: SCHEMA_VERSION,
                ..Default::default()
            }
        };
        Ok(Self { path, snapshot })
    }

    pub(crate) fn restore(&self) -> Result<Option<LiveRestoreState>> {
        let checkpoint = self
            .snapshot
            .checkpoint_json
            .as_deref()
            .and_then(parse_checkpoint_json);
        let account_state = checkpoint.as_ref().and_then(account_state_from_checkpoint);
        let insights: Option<LiveInsightSnapshot> = self
            .snapshot
            .insight_state_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .context("parse local live insight state")?;
        if account_state.is_none()
            && insights.is_none()
            && self.snapshot.order_events.is_empty()
            && self.snapshot.trades.is_empty()
        {
            return Ok(None);
        }
        Ok(Some(LiveRestoreState {
            account_state,
            order_events: self.snapshot.order_events.clone(),
            trades: self.snapshot.trades.clone(),
            insights,
        }))
    }

    pub(crate) fn record(&mut self, update: BacktestStreamUpdate) -> Result<()> {
        if let Some(checkpoint) = update.checkpoint_json {
            self.snapshot.checkpoint_json = Some(checkpoint);
        }
        if let Some(insights) = update.insight_state_json {
            self.snapshot.insight_state_json = Some(insights);
        }
        self.snapshot.order_events.extend(update.order_events);
        self.snapshot.trades.extend(update.trades);
        let parent = self.path.parent().context("local live-state path has no parent")?;
        fs::create_dir_all(parent)?;
        let temporary = self.path.with_extension("json.tmp");
        {
            let mut file = fs::File::create(&temporary)?;
            write_snapshot(&mut file, &self.snapshot)?;
            file.sync_all()?;
        }
        fs::rename(&temporary, &self.path)?;
        Ok(())
    }
}

fn write_snapshot(writer: impl Write, snapshot: &LocalSnapshot) -> Result<()> {
    // JSON escaping emits many small writes. Coalesce them before crossing a
    // Docker bind mount; otherwise a single checkpoint can block the live loop.
    let mut buffered = BufWriter::with_capacity(64 * 1024, writer);
    serde_json::to_writer(&mut buffered, snapshot)?;
    buffered.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
    }

    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }

    #[test]
    fn large_insight_checkpoint_preserves_json_without_tiny_disk_writes() {
        let insights = r#"{"symbol":"TLT","score_direction":0.5}"#.repeat(100_000);
        let snapshot = LocalSnapshot {
            schema_version: SCHEMA_VERSION,
            insight_state_json: Some(insights.clone()),
            ..Default::default()
        };
        let mut sink = CountingWriter::default();
        write_snapshot(&mut sink, &snapshot).unwrap();
        let restored: LocalSnapshot = serde_json::from_slice(&sink.bytes).unwrap();
        assert_eq!(restored.insight_state_json.as_deref(), Some(insights.as_str()));
        assert!(sink.writes < 200, "{} disk writes for one checkpoint", sink.writes);
    }
}
