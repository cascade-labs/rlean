use std::collections::HashMap;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::blocking::{Client, Response};
use rlean_core::{DateTime, Market, Symbol};
use rlean_orders::{Order, OrderStatus, OrderType, TimeInForce, UpdateOrderRequest};
use rust_decimal::Decimal;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{Brokerage, BrokerageHolding, BrokerageOrderSubmission};

/// Configuration for the language-neutral HTTP execution brokerage contract.
#[derive(Debug, Clone)]
pub struct AgentBrokerageConfig {
    pub base_url: String,
    pub account_id: Option<String>,
}

impl AgentBrokerageConfig {
    pub fn new(base_url: impl Into<String>, account_id: Option<String>) -> Self {
        Self {
            base_url: base_url.into(),
            account_id,
        }
    }
}

/// Broker-neutral execution adapter for an external agent over HTTP.
pub struct AgentBrokerage {
    config: AgentBrokerageConfig,
    client: Client,
    metadata: BrokerageMetadata,
    connected: bool,
}

impl AgentBrokerage {
    pub fn new(config: AgentBrokerageConfig) -> Result<Self> {
        blocking_http(move || Self::new_blocking(config))
    }

    fn new_blocking(config: AgentBrokerageConfig) -> Result<Self> {
        let base_url = config.base_url.trim_end_matches('/');
        if base_url.is_empty() {
            bail!("HTTP brokerage URL cannot be empty");
        }
        reqwest::Url::parse(base_url).context("parse HTTP brokerage URL")?;
        let (metadata, client) = loop {
            // Startup may outlive an agent restart. A fresh client per metadata
            // attempt discards transport state from the unavailable service.
            let client = agent_client()?;
            let result = client.get(format!("{base_url}/brokerage")).send()
                .map_err(anyhow::Error::from)
                .and_then(|response| checked(response, "metadata"));
            match result {
                Ok(response) => break (decode::<BrokerageMetadata>(response, "metadata")?, client),
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "Waiting for external brokerage agent; algorithm has not started");
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        };
        if metadata.name.trim().is_empty() || metadata.brokerage_model.trim().is_empty() {
            bail!("HTTP brokerage metadata requires name and brokerage_model");
        }
        let mut broker = Self {
            config: AgentBrokerageConfig {
                base_url: base_url.to_owned(),
                ..config
            },
            client,
            metadata,
            connected: false,
        };
        broker.wait_until_ready()?;
        Ok(broker)
    }

    fn wait_until_ready(&mut self) -> Result<()> {
        blocking_http(|| self.wait_until_ready_blocking())
    }

    fn wait_until_ready_blocking(&mut self) -> Result<()> {
        loop {
            let result = self.client.get(self.url("/ready"))
                .query(&self.account_query()).send()
                .map_err(anyhow::Error::from)
                .and_then(|response| checked(response, "readiness"));
            match result {
                Ok(_) => return Ok(()),
                Err(error) => {
                    let reset_transport = error.downcast_ref::<reqwest::Error>().is_some();
                    if reset_transport {
                        self.client = agent_client()?;
                    }
                    tracing::warn!(error = %format!("{error:#}"), reset_transport,
                        "Waiting for brokerage agent account readiness; trading is blocked");
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        }
    }

    fn get<T: DeserializeOwned + Send>(&self, path: &str) -> Result<T> {
        blocking_http(|| {
            let response = self.client.get(self.url(path))
                .query(&self.account_query()).send()?;
            decode(checked(response, path)?, path)
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.config.base_url, path)
    }

    fn account_query(&self) -> Vec<(&'static str, &str)> {
        self.config
            .account_id
            .as_deref()
            .map(|account| vec![("account_number", account)])
            .unwrap_or_default()
    }

    fn orders(&self, open_only: bool) -> Result<Vec<HttpOrder>> {
        self.get(if open_only { "/orders/open" } else { "/orders" })
    }

    fn submit(&self, order: &Order) -> Result<BrokerageOrderSubmission> {
        blocking_http(|| self.submit_blocking(order))
    }

    fn submit_blocking(&self, order: &Order) -> Result<BrokerageOrderSubmission> {
        let order_type = match order.order_type {
            OrderType::Market => "market",
            OrderType::Limit => "limit",
            other => bail!("HTTP brokerage does not support {other:?} orders"),
        };
        let time_in_force = match order.time_in_force {
            TimeInForce::Day => "day",
            TimeInForce::GoodTilCanceled => "gtc",
            ref other => bail!("HTTP brokerage does not support {other:?} time in force"),
        };
        // Translate a market order to the brokerage's native duration. Limit
        // order duration is an execution instruction and remains unchanged.
        let time_in_force = if order.order_type == OrderType::Market {
            match self.metadata.market_order_time_in_force.as_deref() {
                Some("day") => "day",
                Some("gtc") => "gtc",
                None => time_in_force,
                Some(other) => bail!("Unsupported broker market-order duration: {other}"),
            }
        } else {
            time_in_force
        };
        if order.quantity.is_zero() {
            bail!("HTTP brokerage order quantity cannot be zero");
        }
        let request = PlaceOrderRequest {
            symbol: order.symbol.permtick.to_ascii_uppercase(),
            quantity: order.quantity.abs(),
            action: if order.quantity.is_sign_positive() {
                "buy"
            } else {
                "sell"
            },
            order_type,
            time_in_force,
            limit_price: order.limit_price,
            account_number: self.config.account_id.as_deref(),
            client_order_id: format!("{}:{}", order.created_time, order.id),
        };
        let response = checked(
            self.client.post(self.url("/order")).json(&request).send()?,
            "order submission",
        )?;
        let response: OrderResponse = decode(response, "order submission")?;
        classify_order_submission(response)
    }

    fn cancel(&self, order: &Order) -> Result<()> {
        blocking_http(|| self.cancel_blocking(order))
    }

    fn cancel_blocking(&self, order: &Order) -> Result<()> {
        let order_id = order
            .brokerage_id
            .first()
            .context("HTTP brokerage cancellation requires a brokerage order id")?;
        let response = checked(
            self.client
                .post(self.url("/cancel"))
                .json(&CancelOrderRequest { order_id })
                .send()?,
            "order cancellation",
        )?;
        let response: OrderResponse = decode(response, "order cancellation")?;
        if !response.success {
            bail!("HTTP brokerage rejected cancellation: {}", response.message);
        }
        Ok(())
    }
}

impl Brokerage for AgentBrokerage {
    fn name(&self) -> &str {
        &self.metadata.name
    }

    fn brokerage_model(&self) -> Option<&str> {
        Some(&self.metadata.brokerage_model)
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn connect(&mut self) -> rlean_core::Result<()> {
        self.wait_until_ready()?;
        self.connected = true;
        Ok(())
    }

    fn disconnect(&mut self) {
        self.connected = false;
    }

    fn place_order(&mut self, order: Order) -> rlean_core::Result<bool> {
        Ok(matches!(
            self.place_order_with_brokerage_ids(order)?,
            BrokerageOrderSubmission::Accepted(_)
        ))
    }

    fn place_order_with_brokerage_ids(
        &mut self,
        order: Order,
    ) -> rlean_core::Result<BrokerageOrderSubmission> {
        Ok(self.submit(&order)?)
    }

    fn update_order(&mut self, _order: &Order) -> rlean_core::Result<bool> {
        Ok(false)
    }

    fn can_update_order(&self, _order: &Order, _request: &UpdateOrderRequest) -> bool {
        false
    }

    fn cancel_order(&mut self, order: &Order) -> rlean_core::Result<bool> {
        self.cancel(order)?;
        Ok(true)
    }

    fn get_open_orders(&self) -> Vec<Order> {
        self.orders(true)
            .unwrap_or_else(|error| {
                tracing::error!(%error, "HTTP brokerage open-order query failed");
                Vec::new()
            })
            .into_iter()
            .filter_map(to_order)
            .collect()
    }

    fn get_account_orders(&self) -> Vec<Order> {
        self.orders(false)
            .unwrap_or_else(|error| {
                tracing::error!(%error, "HTTP brokerage account-order query failed");
                Vec::new()
            })
            .into_iter()
            .filter_map(to_order)
            .collect()
    }

    fn get_cash_balance(&self) -> Vec<(String, Decimal)> {
        self.get::<Vec<CashBalance>>("/cash")
            .map(|rows| {
                rows.into_iter()
                    .map(|row| (row.currency, row.amount))
                    .collect()
            })
            .unwrap_or_else(|error| {
                tracing::error!(%error, "HTTP brokerage cash query failed");
                Vec::new()
            })
    }

    fn get_account_holdings(&self) -> HashMap<Symbol, Decimal> {
        self.get_account_detailed_holdings()
            .into_iter()
            .map(|holding| (holding.symbol, holding.quantity))
            .collect()
    }

    fn get_account_detailed_holdings(&self) -> Vec<BrokerageHolding> {
        self.get::<Vec<HttpHolding>>("/holdings")
            .map(|rows| rows.into_iter().map(to_holding).collect())
            .unwrap_or_else(|error| {
                tracing::error!(%error, "HTTP brokerage holdings query failed");
                Vec::new()
            })
    }
}

/// The brokerage trait is synchronous, including when called by the async live
/// runner. Reqwest's blocking API must execute outside Tokio's runtime context:
/// long retry loops otherwise exhaust its cooperative budget (and debug builds
/// reject blocking runtime creation outright). Return decoded values only, so
/// response-body polling also stays on the ordinary worker thread.
fn blocking_http<T: Send>(operation: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    if tokio::runtime::Handle::try_current().is_err() {
        return operation();
    }
    std::thread::scope(|scope| scope.spawn(operation).join())
        .map_err(|_| anyhow::anyhow!("External agent HTTP worker panicked"))?
}

fn agent_client() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(4)
        .build()?)
}

fn checked(response: Response, operation: &str) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().unwrap_or_default();
    bail!("HTTP brokerage {operation} failed with HTTP {status}: {body}")
}

fn decode<T: DeserializeOwned>(response: Response, operation: &str) -> Result<T> {
    response
        .json()
        .with_context(|| format!("decode HTTP brokerage {operation} response"))
}

fn classify_order_submission(response: OrderResponse) -> Result<BrokerageOrderSubmission> {
    if !response.success {
        return Ok(BrokerageOrderSubmission::Rejected(response.message));
    }
    let brokerage_id = response
        .order
        .map(|order| order.order_id)
        .filter(|id| !id.is_empty())
        .context("HTTP brokerage accepted order without an order id")?;
    Ok(BrokerageOrderSubmission::Accepted(vec![brokerage_id]))
}

fn to_holding(row: HttpHolding) -> BrokerageHolding {
    BrokerageHolding {
        symbol: Symbol::create_equity(&row.symbol, &Market::usa()),
        quantity: row.quantity,
        average_price: row.average_buy_price,
        market_price: row.last_price,
    }
}

fn to_order(raw: HttpOrder) -> Option<Order> {
    let sign = if raw.side.eq_ignore_ascii_case("buy") {
        Decimal::ONE
    } else {
        -Decimal::ONE
    };
    let time = raw
        .updated_at
        .as_deref()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| DateTime::from(value.to_utc()))
        .unwrap_or_else(DateTime::now);
    let mut order = Order::market(
        stable_order_id(&raw.order_id),
        Symbol::create_equity(&raw.symbol, &Market::usa()),
        raw.quantity * sign,
        time,
        "",
    );
    order.brokerage_id = vec![raw.order_id];
    order.order_type = match raw.order_type.as_str() {
        "market" => OrderType::Market,
        "limit" => OrderType::Limit,
        _ => return None,
    };
    order.time_in_force = match raw.time_in_force.as_str() {
        "gfd" | "day" => TimeInForce::Day,
        "gtc" => TimeInForce::GoodTilCanceled,
        _ => TimeInForce::Day,
    };
    order.status = order_status(&raw.state);
    order.filled_quantity = raw.filled_quantity * sign;
    order.average_fill_price = raw.average_price.unwrap_or_default();
    order.limit_price = raw.limit_price;
    Some(order)
}

fn stable_order_id(value: &str) -> i64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    i64::from_ne_bytes(hash.to_ne_bytes())
}

fn order_status(value: &str) -> OrderStatus {
    match value.to_ascii_lowercase().as_str() {
        "filled" => OrderStatus::Filled,
        "partially_filled" | "partially-filled" => OrderStatus::PartiallyFilled,
        "cancelled" | "canceled" | "expired" | "failed" => OrderStatus::Canceled,
        "rejected" => OrderStatus::Invalid,
        "cancel_pending" | "pending_cancel" => OrderStatus::CancelPending,
        _ => OrderStatus::Submitted,
    }
}

#[derive(Debug, Deserialize)]
struct BrokerageMetadata {
    name: String,
    brokerage_model: String,
    #[serde(default)]
    market_order_time_in_force: Option<String>,
}

#[derive(Debug, Serialize)]
struct PlaceOrderRequest<'a> {
    client_order_id: String,
    symbol: String,
    quantity: Decimal,
    action: &'a str,
    order_type: &'a str,
    time_in_force: &'a str,
    limit_price: Option<Decimal>,
    account_number: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct CancelOrderRequest<'a> {
    order_id: &'a str,
}

#[derive(Debug, Deserialize)]
struct OrderResponse {
    success: bool,
    message: String,
    order: Option<HttpOrder>,
}

#[derive(Debug, Deserialize)]
struct HttpOrder {
    order_id: String,
    symbol: String,
    side: String,
    order_type: String,
    time_in_force: String,
    state: String,
    quantity: Decimal,
    filled_quantity: Decimal,
    limit_price: Option<Decimal>,
    average_price: Option<Decimal>,
    updated_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HttpHolding {
    symbol: String,
    quantity: Decimal,
    average_buy_price: Decimal,
    last_price: Decimal,
}

#[derive(Debug, Deserialize)]
struct CashBalance {
    currency: String,
    amount: Decimal,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_preserve_client_order_identity_over_http() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut identities = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" { break; }
                    if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                identities.push((request["client_order_id"].as_str().unwrap().to_owned(),
                                 request["time_in_force"].as_str().unwrap().to_owned()));
                let response = r#"{"success":true,"message":"Queued at gateway","order":{"order_id":"agent-123","symbol":"SPY","side":"buy","order_type":"market","time_in_force":"day","state":"submitted","quantity":1,"filled_quantity":0,"limit_price":null,"average_price":null,"updated_at":null}}"#;
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
            }
            identities
        });
        let broker = AgentBrokerage {
            config: AgentBrokerageConfig::new(format!("http://{address}"), Some("account".into())),
            client: Client::builder().timeout(Duration::from_secs(5)).build().unwrap(),
            metadata: BrokerageMetadata { name: "test".into(), brokerage_model: "test".into(),
                                          market_order_time_in_force: Some("day".into()) },
            connected: true,
        };
        let mut order = Order::market(7, Symbol::create_equity("SPY", &Market::usa()), Decimal::ONE, DateTime::now(), "");
        broker.submit(&order).unwrap();
        order.time = DateTime::now();
        broker.submit(&order).unwrap();
        order.id = 8;
        order.order_type = OrderType::Limit;
        order.limit_price = Some(Decimal::from(100));
        broker.submit(&order).unwrap();
        let identities = server.join().unwrap();
        assert_eq!(identities[0].0, identities[1].0);
        assert_ne!(identities[0].0, identities[2].0);
        assert_eq!((&identities[0].1, &identities[1].1, &identities[2].1),
                   (&"day".to_string(), &"day".to_string(), &"gtc".to_string()));
    }

    #[test]
    fn structured_order_rejection_is_terminal() {
        let result = classify_order_submission(OrderResponse {
            success: false,
            message: "Insufficient buying power".to_string(),
            order: None,
        })
        .unwrap();

        assert_eq!(
            result,
            BrokerageOrderSubmission::Rejected("Insufficient buying power".to_string())
        );
    }

    #[test]
    fn accepted_order_without_id_is_a_transport_contract_error() {
        let error = classify_order_submission(OrderResponse {
            success: true,
            message: "accepted".to_string(),
            order: None,
        })
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("accepted order without an order id"));
    }

    #[test]
    fn normalizes_http_order_into_lean_order() {
        let order = to_order(HttpOrder {
            order_id: "broker-123".to_owned(),
            symbol: "SPY".to_owned(),
            side: "sell".to_owned(),
            order_type: "limit".to_owned(),
            time_in_force: "gfd".to_owned(),
            state: "partially_filled".to_owned(),
            quantity: Decimal::from(10),
            filled_quantity: Decimal::from(4),
            limit_price: Some(Decimal::new(50_025, 2)),
            average_price: Some(Decimal::new(50_010, 2)),
            updated_at: Some("2026-08-05T14:31:00Z".to_owned()),
        })
        .expect("supported order");

        assert_eq!(order.quantity, Decimal::from(-10));
        assert_eq!(order.filled_quantity, Decimal::from(-4));
        assert_eq!(order.status, OrderStatus::PartiallyFilled);
        assert_eq!(order.time_in_force, TimeInForce::Day);
        assert_eq!(order.brokerage_id, ["broker-123"]);
    }

    #[test]
    fn stable_broker_order_ids_are_repeatable_and_distinct() {
        assert_eq!(stable_order_id("abc"), stable_order_id("abc"));
        assert_ne!(stable_order_id("abc"), stable_order_id("def"));
    }
    #[test]
    fn agent_recovers_from_http_and_transport_failures_for_the_selected_account() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for index in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                requests.push(request);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() { break; }
                }
                // Lose the connection once during each startup phase, as can
                // happen when the external service is replaced.
                if index == 0 || index == 3 { continue; }
                let (status, body) = match index {
                    1 | 4 => ("503 Service Unavailable", "{}"),
                    2 => ("200 OK", r#"{"name":"External Agent","brokerage_model":"Fidelity"}"#),
                    _ => ("200 OK", "{}"),
                };
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
            requests
        });
        let broker = AgentBrokerage::new(AgentBrokerageConfig::new(
            format!("http://{address}"), Some("test-account".into())
        )).unwrap();
        assert!(!broker.connected);
        let requests = server.join().unwrap();
        assert!(requests[..3].iter().all(|request| request.starts_with("GET /brokerage ")));
        assert!(requests[3..].iter().all(|request| request.starts_with("GET /ready?account_number=test-account ")));
    }

    #[test]
    fn synchronous_agent_http_works_inside_tokio_beyond_its_cooperative_budget() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let count = 180;
        let server = std::thread::spawn(move || {
            for index in 0..count + 2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() { break; }
                }
                let body = match index {
                    0 => r#"{"name":"External Agent","brokerage_model":"Fidelity"}"#,
                    1 => "{}",
                    _ => r#"[{"currency":"USD","amount":123}]"#,
                };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let broker = AgentBrokerage::new(AgentBrokerageConfig::new(
                format!("http://{address}"), Some("test-account".into()),
            )).unwrap();
            for _ in 0..count {
                assert_eq!(broker.get_cash_balance(), vec![("USD".into(), Decimal::from(123))]);
            }
        });
        server.join().unwrap();
    }

}
