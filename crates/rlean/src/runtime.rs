use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rlean_brokerages::{
    Brokerage, AgentBrokerage, AgentBrokerageConfig, TradierBrokerage, TradierBrokerageConfig,
    TradierEnvironment as TradierBrokerageEnvironment,
};
use rlean_data_providers::LiveDataProvider;
use rlean_data_providers::{
    CacheFirstHistoryProvider, DirectHistoryProvider, DroppedCacheWrites, FredConfig,
    FredHistoricalDataProvider, HistoricalDataProvider, MassiveConfig,
    MassiveHistoricalDataProvider, MassiveLiveConfig, MassiveLiveDataProvider,
    RoutedLiveDataProvider, ThetaDataConfig, ThetaDataHistoricalDataProvider,
    TradierEnvironment as TradierDataEnvironment, TradierLiveDataProvider, TradierMarketDataConfig,
    VerglasCustomLiveDataProvider, VerglasHistoricalDataStore,
};
use verglas_sdk::{Client as VerglasClient, ConnectOptions, Database};

use crate::cli::RunArgs;
use crate::config;

pub(crate) fn backtest_progress_bar() -> indicatif::ProgressBar {
    let bar = indicatif::ProgressBar::new(100);
    let style = indicatif::ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos:>3}% {msg}",
    )
    .unwrap_or_else(|_| indicatif::ProgressStyle::default_bar())
    .progress_chars("=> ");
    bar.set_style(style);
    bar.enable_steady_tick(Duration::from_millis(250));
    bar
}

/// Builds the historical provider and, when Verglas backs it, the tally of
/// canonical cache batches it drops. The caller reports the tally when its run
/// finishes. Without Verglas there is no cache tier and therefore no tally.
pub(crate) async fn historical_data_provider(
    args: &RunArgs,
    verglas: Option<Database>,
) -> Result<(Arc<dyn HistoricalDataProvider>, Option<DroppedCacheWrites>)> {
    let name = args
        .data_provider_historical
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("a historical data provider is required"))?;
    let global = config::GlobalConfig::load()?;
    let provider: Arc<dyn HistoricalDataProvider> = match name {
        "massive" => {
            let provider_cfg = global.get_provider("massive");
            let api_key = provider_cfg
                .get("api_key")
                .map(String::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "historical provider massive requires config key massive.api_key"
                    )
                })?;
            let mut provider_config = MassiveConfig::new(api_key);
            if let Some(requests_per_second) = optional_f64(&provider_cfg, "requests_per_second") {
                provider_config.requests_per_second = requests_per_second;
            }
            Arc::new(MassiveHistoricalDataProvider::new(provider_config)?)
        }
        "thetadata" => {
            let provider_cfg = global.get_provider("thetadata");
            let api_key = optional_string(&provider_cfg, "api_key");
            let mut provider_config = ThetaDataConfig::new(api_key);
            if let Some(base_url) = optional_string(&provider_cfg, "base_url") {
                provider_config.base_url = base_url;
            }
            if let Some(max_concurrent) = optional_usize(&provider_cfg, "max_concurrent") {
                provider_config.max_concurrent = max_concurrent.max(1);
            }
            if let Some(requests_per_second) = optional_f64(&provider_cfg, "requests_per_second") {
                provider_config.requests_per_second = requests_per_second;
            }
            Arc::new(ThetaDataHistoricalDataProvider::new(provider_config)?)
        }
        other => bail!("unsupported historical data provider '{other}'"),
    };
    let mut providers = vec![provider];
    // The risk-free rate publisher is selected independently of the market-data
    // provider: it serves one global series and no bars.
    providers.extend(risk_free_interest_rate_provider()?);
    // Without a canonical cache the provider chain is the whole history stack:
    // every request goes to the vendor and nothing is persisted for later runs.
    let Some(verglas) = verglas else {
        let provider = DirectHistoryProvider::new(providers)?;
        tracing::info!(
            provider = name,
            "Configured uncached historical data provider; Verglas is not configured"
        );
        return Ok((Arc::new(provider), None));
    };
    let store = Arc::new(VerglasHistoricalDataStore::new(verglas).await?);
    let dropped_cache_writes = store.dropped_cache_writes();
    let provider = CacheFirstHistoryProvider::new(store, providers)?;
    tracing::info!(
        provider = name,
        "Configured cache-first historical data provider"
    );
    Ok((Arc::new(provider), Some(dropped_cache_writes)))
}

/// FRED publishes the discount-window primary credit rate that LEAN's
/// `InterestRateProvider` reads. An unconfigured key is a legitimate
/// deployment, not a failure: the run then serves whatever rates are already
/// cached and otherwise falls back to LEAN's default rate.
fn risk_free_interest_rate_provider() -> Result<Option<Arc<dyn HistoricalDataProvider>>> {
    let provider_cfg = config::GlobalConfig::load()?.get_provider("fred");
    let Some(api_key) = optional_string(&provider_cfg, "api_key") else {
        tracing::warn!(
            "config key fred.api_key is not set; risk-free interest rates will not be refreshed \
             from FRED"
        );
        return Ok(None);
    };
    let mut provider_config = FredConfig::new(api_key);
    if let Some(base_url) = optional_string(&provider_cfg, "base_url") {
        provider_config.base_url = base_url;
    }
    if let Some(series_id) = optional_string(&provider_cfg, "series_id") {
        provider_config.series_id = series_id;
    }
    Ok(Some(Arc::new(FredHistoricalDataProvider::new(
        provider_config,
    )?)))
}

pub(crate) async fn live_data_provider(
    args: &RunArgs,
    verglas: Option<Database>,
    consumer_group: &str,
) -> Result<Arc<dyn LiveDataProvider>> {
    let name = args
        .live_data_feed
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("live trading requires --live-data-feed"))?;
    let global = config::GlobalConfig::load()?;
    let market: Arc<dyn LiveDataProvider> = match name {
        "massive" => {
            let provider_cfg = global.get_provider("massive");
            let api_key = required_string(&provider_cfg, "api_key", "massive")?;
            let relay_url = optional_string(&provider_cfg, "live_websocket_base_url");
            let relay_token = optional_string(&provider_cfg, "live_relay_token");
            let live_config = match (relay_url, relay_token) {
                (Some(url), Some(token)) => {
                    MassiveLiveConfig::new(api_key).with_websocket_relay(url, token)?
                }
                (None, None) => MassiveLiveConfig::new(api_key),
                _ => bail!(
                    "massive.live_websocket_base_url and massive.live_relay_token must be set together"
                ),
            };
            Arc::new(MassiveLiveDataProvider::new(live_config)?)
        }
        "tradier" => {
            let provider_cfg = global.get_provider("tradier");
            // Tradier sandbox tokens can route paper orders but commonly lack
            // the streaming scope. Allow market data to use a separate live
            // token/environment while keeping the execution credentials in the
            // canonical access_token/environment fields.
            let token = optional_string(&provider_cfg, "market_data_access_token")
                .or_else(|| optional_string(&provider_cfg, "access_token"))
                .ok_or_else(|| {
                    anyhow::anyhow!("tradier requires config key tradier.access_token")
                })?;
            let data_environment = optional_string(&provider_cfg, "market_data_environment")
                .or_else(|| optional_string(&provider_cfg, "environment"));
            let environment = match data_environment.as_deref() {
                Some("paper") | Some("sandbox") => TradierDataEnvironment::Paper,
                _ => TradierDataEnvironment::Live,
            };
            Arc::new(TradierLiveDataProvider::new(TradierMarketDataConfig::new(
                token,
                environment,
            ))?)
        }
        other => bail!("unsupported live data provider '{other}'"),
    };
    // Custom data is published into Verglas by operator applications. With no
    // gateway there is no custom feed to route to, so the market provider
    // serves the whole subscription set on its own.
    let Some(verglas) = verglas else {
        return Ok(market);
    };
    let custom: Arc<dyn LiveDataProvider> =
        Arc::new(VerglasCustomLiveDataProvider::new(verglas, consumer_group.to_owned()).await?);
    Ok(Arc::new(RoutedLiveDataProvider::new(market, custom)))
}

pub(crate) fn execution_brokerage(args: &RunArgs) -> Result<Option<Box<dyn Brokerage>>> {
    let name = args
        .brokerage
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("live trading requires --brokerage"))?;
    if matches!(name, "paper" | "paperbrokerage") {
        return Ok(None);
    }
    match name {
        "agent" => {
            if args.brokerage_account.as_deref().map(str::trim).filter(|value| !value.is_empty()).is_none() {
                anyhow::bail!("Agent brokerage requires an explicit --brokerage-account");
            }
            let url = args
                .brokerage_url
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("Agent brokerage requires --brokerage-url"))?;
            Ok(Some(Box::new(AgentBrokerage::new(
                AgentBrokerageConfig::new(url, args.brokerage_account.clone()),
            )?)))
        }
        "tradier" | "tradierbrokerage" => {
            let provider_cfg = config::GlobalConfig::load()?.get_provider("tradier");
            let token = required_string(&provider_cfg, "access_token", "tradier")?;
            let account = args
                .brokerage_account
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| optional_string(&provider_cfg, "account_number"))
                .ok_or_else(|| anyhow::anyhow!("Tradier brokerage requires --brokerage-account"))?;
            let environment = match optional_string(&provider_cfg, "environment").as_deref() {
                Some("paper") | Some("sandbox") => TradierBrokerageEnvironment::Paper,
                _ => TradierBrokerageEnvironment::Live,
            };
            Ok(Some(Box::new(TradierBrokerage::new(
                TradierBrokerageConfig::new(token, account, environment),
            )?)))
        }
        other => bail!("unsupported execution brokerage '{other}'"),
    }
}

fn required_string(
    values: &std::collections::BTreeMap<String, String>,
    key: &str,
    provider: &str,
) -> Result<String> {
    optional_string(values, key)
        .ok_or_else(|| anyhow::anyhow!("{provider} requires config key {provider}.{key}"))
}

fn optional_string(
    values: &std::collections::BTreeMap<String, String>,
    key: &str,
) -> Option<String> {
    values
        .get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn optional_usize(values: &std::collections::BTreeMap<String, String>, key: &str) -> Option<usize> {
    values.get(key).and_then(|value| value.trim().parse().ok())
}

fn optional_f64(values: &std::collections::BTreeMap<String, String>, key: &str) -> Option<f64> {
    values.get(key).and_then(|value| value.trim().parse().ok())
}

/// Connects once to the configured Verglas gateway and selects one database.
///
/// `None` means this machine has no Verglas configured at all, which is a
/// supported deployment: the run then serves history straight from its
/// providers and keeps no run catalog. A gateway that *is* configured but
/// cannot be reached stays fatal, because that is a broken deployment rather
/// than an intentionally cache-less one.
pub(crate) async fn connect_verglas(
    global_config: &config::GlobalConfig,
) -> Result<Option<Database>> {
    let Some(settings) = config::verglas_settings(global_config)? else {
        return Ok(None);
    };
    // The configured endpoint is the stable Verglas gateway. Bind query,
    // catalog, and write traffic to it explicitly so a gateway deployed on the
    // Docker host cannot redirect the client to its own loopback address from
    // `/admin/access` discovery metadata.
    let mut options =
        ConnectOptions::new(settings.endpoint.clone()).with_query_uri(settings.endpoint.clone());
    if let Some(access_uri) = settings.access_uri.clone() {
        options = options.with_access_uri(access_uri);
    }
    if let Some(value) = settings.token.as_ref() {
        options = options.with_token(value);
    }
    let client = VerglasClient::connect(options).await.with_context(|| {
        format!(
            "connect to Verglas database {} at {}",
            settings.database, settings.endpoint
        )
    })?;
    client
        .database(&settings.database)
        .context("bind Verglas client to configured database")
        .map(Some)
}

/// Verglas for the commands that only exist to read the run catalog. They have
/// nothing to fall back to, so an unconfigured gateway is an error here even
/// though it is legitimate for a run.
pub(crate) async fn require_verglas(global_config: &config::GlobalConfig) -> Result<Database> {
    connect_verglas(global_config).await?.ok_or_else(|| {
        anyhow::anyhow!(
            "Verglas is not configured; set verglas_database and verglas_endpoint \
             (or VERGLAS_DATABASE / VERGLAS_ENDPOINT)"
        )
    })
}

pub(crate) fn resolve_strategy_file(path: PathBuf) -> Result<PathBuf> {
    if path.is_dir() {
        let candidate = path.join("main.py");
        if candidate.exists() {
            return Ok(candidate);
        }
        bail!(
            "'{}' is a directory but contains no main.py. \
             Pass the strategy file directly or run `rlean create-project` to scaffold one.",
            path.display()
        );
    }
    Ok(path)
}

pub(crate) fn parse_algorithm_parameters_for_strategy(
    strategy: &Path,
    raw: &[String],
) -> Result<HashMap<String, String>> {
    let mut parameters = project_config_parameters(strategy)?;
    parameters.extend(parse_algorithm_parameters(raw)?);
    Ok(parameters)
}

fn parse_algorithm_parameters(raw: &[String]) -> Result<HashMap<String, String>> {
    let mut parameters = HashMap::new();
    for item in raw {
        let Some((key, value)) = item.split_once('=') else {
            bail!("invalid algorithm parameter '{item}', expected KEY=VALUE");
        };
        if key.is_empty() {
            bail!("invalid algorithm parameter '{item}', key cannot be empty");
        }
        parameters.insert(key.to_string(), value.to_string());
    }
    Ok(parameters)
}

fn project_config_parameters(strategy: &Path) -> Result<HashMap<String, String>> {
    let project_dir = strategy.parent().unwrap_or_else(|| Path::new("."));
    let path = project_dir.join("config.json");
    if !path.exists() {
        return Ok(HashMap::new());
    }

    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let config: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    let Some(parameters) = config.get("parameters") else {
        return Ok(HashMap::new());
    };
    let Some(parameters) = parameters.as_object() else {
        bail!("project config parameters must be an object");
    };

    parameters
        .clone()
        .into_iter()
        .map(|(key, value)| Ok((key, project_parameter_value_to_string(value)?)))
        .collect()
}

fn project_parameter_value_to_string(value: serde_json::Value) -> Result<String> {
    match value {
        serde_json::Value::String(value) => Ok(value),
        serde_json::Value::Number(value) => Ok(value.to_string()),
        serde_json::Value::Bool(value) => Ok(value.to_string()),
        serde_json::Value::Null => bail!("project config parameter values cannot be null"),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            bail!("project config parameter values must be strings, numbers, or booleans")
        }
    }
}

pub(crate) fn ensure_python_baseline_packages() -> Result<()> {
    let python = std::env::var("RLEAN_PYTHON").unwrap_or_else(|_| "python3".to_string());
    let packages = ["numpy", "pandas", "scipy"];
    let site_packages = rlean_python_site_packages(&python)?;
    let import_check = packages
        .iter()
        .map(|pkg| format!("import {pkg}"))
        .collect::<Vec<_>>()
        .join("; ");

    let check = python_import_check(&python, &site_packages, &import_check);
    if matches!(check, Ok(status) if status.success()) {
        return Ok(());
    }

    eprintln!(
        "Python baseline packages missing for {python}; installing LEAN-compatible defaults into {}: {}",
        site_packages.display(),
        packages.join(", ")
    );

    std::fs::create_dir_all(&site_packages)?;
    if install_python_baseline_with_uv(&site_packages, packages).is_err() {
        install_python_baseline_with_pip(&python, packages)?;
    }

    let recheck = python_import_check(&python, &site_packages, &import_check)
        .map_err(|e| anyhow::anyhow!("failed to verify Python baseline packages: {e}"))?;
    if !recheck.success() {
        bail!(
            "Python baseline packages still cannot be imported by {python}. \
             Set RLEAN_PYTHON to the interpreter used by the embedded Python runtime."
        );
    }

    Ok(())
}

fn python_import_check(
    python: &str,
    site_packages: &Path,
    import_check: &str,
) -> std::io::Result<std::process::ExitStatus> {
    ProcessCommand::new(python)
        .env("PYTHONPATH", site_packages)
        .arg("-c")
        .arg(import_check)
        .status()
}

fn install_python_baseline_with_uv(site_packages: &Path, packages: [&str; 3]) -> Result<()> {
    let python_platform = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "aarch64") => "aarch64-manylinux_2_28",
        ("linux", "x86_64") => "x86_64-manylinux_2_28",
        _ => "aarch64-apple-darwin",
    };

    let status = ProcessCommand::new("uv")
        .args([
            "pip",
            "install",
            "--target",
            site_packages.to_string_lossy().as_ref(),
            "--python-version",
            "3.14",
            "--python-platform",
            python_platform,
        ])
        .args(packages)
        .status()
        .map_err(|e| anyhow::anyhow!("failed to run `uv pip install`: {e}"))?;
    if !status.success() {
        bail!("`uv pip install` failed");
    }
    Ok(())
}

fn install_python_baseline_with_pip(python: &str, packages: [&str; 3]) -> Result<()> {
    let ensurepip_status = ProcessCommand::new(python)
        .args(["-m", "ensurepip", "--upgrade"])
        .status();
    if !matches!(ensurepip_status, Ok(status) if status.success()) {
        eprintln!("Warning: `{python} -m ensurepip --upgrade` did not complete successfully");
    }

    let status = ProcessCommand::new(python)
        .args(["-m", "pip", "install", "--upgrade"])
        .args(packages)
        .status()
        .map_err(|e| {
            anyhow::anyhow!(
                "failed to run `{python} -m pip install --upgrade numpy pandas scipy`: {e}"
            )
        })?;
    if !status.success() {
        bail!(
            "failed to install Python baseline packages for {python}. \
             Install them manually with `{python} -m pip install --upgrade numpy pandas scipy`, \
             or set RLEAN_PYTHON to the Python interpreter rlean should use."
        );
    }
    Ok(())
}

fn rlean_python_site_packages(python: &str) -> Result<PathBuf> {
    let tag = ProcessCommand::new(python)
        .arg("-c")
        .arg("import sys; print(f'cp{sys.version_info.major}{sys.version_info.minor}')")
        .output()
        .map_err(|e| anyhow::anyhow!("failed to query Python version from {python}: {e}"))?;
    if !tag.status.success() {
        bail!("failed to query Python version from {python}");
    }
    let tag = String::from_utf8(tag.stdout)
        .context("Python version output was not UTF-8")?
        .trim()
        .to_string();

    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join(".rlean")
        .join("python")
        .join(tag)
        .join("site-packages"))
}

/// Derive a human-readable strategy name from a strategy file path.
///
/// Rules (matching C# LEAN's project-name convention):
///  - If the file is `main.py`, use the parent directory name.
///  - Otherwise use the file stem (filename without extension).
///  - Falls back to `"strategy"` when neither can be determined.
pub(crate) fn strategy_name_from_path(strategy: &Path) -> String {
    let stem = strategy
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("strategy")
        .to_string();
    if stem == "main" {
        strategy
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("strategy")
            .to_string()
    } else {
        stem
    }
}

/// Stable timestamped name used for live deployment snapshots.
pub(crate) fn backtest_dir_name(
    datetime: chrono::DateTime<chrono::Utc>,
    strategy_name: &str,
) -> String {
    format!("{}_{}", datetime.format("%Y-%m-%d_%H%M%S"), strategy_name)
}

pub(crate) fn validate_strategy_path(path: &Path) -> Result<()> {
    if !path.exists() {
        bail!("Strategy file not found: {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_strategy_name_main_py_uses_parent_dir() {
        let p = Path::new("sma_crossover/main.py");
        assert_eq!(strategy_name_from_path(p), "sma_crossover");
    }

    #[test]
    fn test_strategy_name_non_main_uses_stem() {
        let p = Path::new("sma_crossover/my_algo.py");
        assert_eq!(strategy_name_from_path(p), "my_algo");
    }

    #[test]
    fn test_strategy_name_absolute_path_main_py() {
        let p = Path::new("/home/user/strategies/etf_blend/main.py");
        assert_eq!(strategy_name_from_path(p), "etf_blend");
    }

    #[test]
    fn test_strategy_name_absolute_path_named_file() {
        let p = Path::new("/home/user/strategies/signal_generator.py");
        assert_eq!(strategy_name_from_path(p), "signal_generator");
    }

    #[test]
    fn test_strategy_name_non_main_file() {
        let p = Path::new("strategies/my_strategy.py");
        assert_eq!(strategy_name_from_path(p), "my_strategy");
    }

    #[test]
    fn test_project_config_parameters_are_loaded_and_cli_overrides() {
        let root =
            std::env::temp_dir().join(format!("rlean-project-params-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.py"), "").unwrap();
        std::fs::write(
            root.join("config.json"),
            r#"{
  "algorithm-language": "python",
  "parameters": {
    "max_holds": "30",
    "enabled": true,
    "threshold": 2.5
  },
  "description": "",
  "local-id": 123
}"#,
        )
        .unwrap();

        let parameters = parse_algorithm_parameters_for_strategy(
            &root.join("main.py"),
            &["max_holds=12".to_string(), "extra=value".to_string()],
        )
        .unwrap();

        assert_eq!(parameters.get("max_holds").map(String::as_str), Some("12"));
        assert_eq!(parameters.get("enabled").map(String::as_str), Some("true"));
        assert_eq!(parameters.get("threshold").map(String::as_str), Some("2.5"));
        assert_eq!(parameters.get("extra").map(String::as_str), Some("value"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_project_config_parameters_do_not_require_project_metadata() {
        let root = std::env::temp_dir().join(format!(
            "rlean-project-params-minimal-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.py"), "").unwrap();
        std::fs::write(
            root.join("config.json"),
            r#"{"environment": "backtesting"}"#,
        )
        .unwrap();

        let parameters = parse_algorithm_parameters_for_strategy(
            &root.join("main.py"),
            &["max_holds=12".to_string()],
        )
        .unwrap();

        assert_eq!(parameters.get("max_holds").map(String::as_str), Some("12"));
        assert_eq!(parameters.len(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }
}
