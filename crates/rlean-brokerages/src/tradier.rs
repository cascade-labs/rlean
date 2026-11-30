use std::collections::HashMap;

use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use reqwest::blocking::{Client, Response};
use rlean_core::{
    format_option_ticker, DateTime, Market, OptionRight, OptionStyle, SecurityType, Symbol,
    SymbolOptionsExt,
};
use rlean_orders::{Order, OrderLeg, OrderLegFill, OrderStatus, OrderType, TimeInForce};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::{Brokerage, BrokerageHolding, BrokerageOrderSubmission};

const LIVE_BASE: &str = "https://api.tradier.com/v1";
const PAPER_BASE: &str = "https://sandbox.tradier.com/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradierEnvironment {
    Live,
    Paper,
}

#[derive(Debug, Clone)]
pub struct TradierBrokerageConfig {
    pub access_token: String,
    pub account_id: String,
    pub environment: TradierEnvironment,
    pub base_url: String,
}

impl TradierBrokerageConfig {
    pub fn new(
        access_token: impl Into<String>,
        account_id: impl Into<String>,
        environment: TradierEnvironment,
    ) -> Self {
        Self {
            access_token: access_token.into(),
            account_id: account_id.into(),
            environment,
            base_url: match environment {
                TradierEnvironment::Live => LIVE_BASE,
                TradierEnvironment::Paper => PAPER_BASE,
            }
            .to_string(),
        }
    }
}

pub struct TradierBrokerage {
    config: TradierBrokerageConfig,
    client: Client,
    connected: bool,
}

impl TradierBrokerage {
    pub fn new(config: TradierBrokerageConfig) -> Result<Self> {
        if config.access_token.trim().is_empty() {
            bail!("Tradier brokerage access token cannot be empty");
        }
        if config.account_id.trim().is_empty() {
            bail!("Tradier brokerage account id cannot be empty");
        }
        Ok(Self {
            config,
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .pool_max_idle_per_host(4)
                .build()?,
            connected: false,
        })
    }

    fn account_get<T: DeserializeOwned>(&self, suffix: &str) -> Result<T> {
        checked(
            self.client
                .get(format!(
                    "{}/accounts/{}/{}",
                    self.config.base_url.trim_end_matches('/'),
                    self.config.account_id,
                    suffix
                ))
                .bearer_auth(&self.config.access_token)
                .header("Accept", "application/json")
                .send()?,
            suffix,
        )?
        .json()
        .context("decode Tradier account response")
    }

    fn positions(&self) -> Result<Vec<TradierPosition>> {
        let response: PositionsResponse = self.account_get("positions")?;
        normalize_collection(response.positions, "position")
    }

    fn orders(&self) -> Result<Vec<TradierOrder>> {
        let response: OrdersResponse = self.account_get("orders")?;
        normalize_collection(response.orders, "order")
    }

    fn balance(&self) -> Result<TradierBalance> {
        Ok(self.account_get::<BalanceResponse>("balances")?.balances)
    }

    fn quotes(&self, symbols: &[String]) -> Result<HashMap<String, Decimal>> {
        if symbols.is_empty() {
            return Ok(HashMap::new());
        }
        let response = checked(
            self.client
                .get(format!(
                    "{}/markets/quotes",
                    self.config.base_url.trim_end_matches('/')
                ))
                .bearer_auth(&self.config.access_token)
                .header("Accept", "application/json")
                .query(&[
                    ("symbols", symbols.join(",")),
                    ("greeks", "false".to_string()),
                ])
                .send()?,
            "position quotes",
        )?;
        let response: QuotesResponse = response.json()?;
        let quotes: Vec<TradierQuote> =
            normalize_collection(response.quotes.map(|quotes| quotes.quote), "quote")?;
        Ok(quotes
            .into_iter()
            .filter_map(|quote| {
                positive_decimal(quote.last)
                    .or_else(|| {
                        Some(
                            (positive_decimal(quote.bid)? + positive_decimal(quote.ask)?)
                                / Decimal::TWO,
                        )
                    })
                    .map(|price| (quote.symbol.to_ascii_uppercase(), price))
            })
            .collect())
    }

    fn submit(&self, order: &Order) -> Result<String> {
        let mut wire_order = order.clone();
        wire_order.tag = if wire_order.tag.trim().is_empty() {
            format!("rlean-{}", wire_order.id)
        } else {
            format!("rlean-{}:{}", wire_order.id, wire_order.tag.trim())
        };
        // A prior POST can reach Tradier even when its response is lost. Match
        // the deterministic engine-order tag before retrying so the same
        // atomic spread can never be submitted twice after an ambiguous error.
        if let Some(existing) = self
            .orders()?
            .into_iter()
            .find(|existing| existing.tag == wire_order.tag)
        {
            return Ok(existing.id.to_string());
        }
        let positions = self
            .positions()?
            .into_iter()
            .map(|position| (position.symbol.to_ascii_uppercase(), position.quantity))
            .collect::<HashMap<_, _>>();
        let mut params = order_params(&wire_order, &positions)?;

        // Tradier recommends sending the complete order with preview=true and
        // submitting the identical payload only when the preview succeeds.
        params.push(("preview".to_string(), "true".to_string()));
        let preview = decode_order_response(
            checked(
                self.client
                    .post(format!(
                        "{}/accounts/{}/orders",
                        self.config.base_url.trim_end_matches('/'),
                        self.config.account_id
                    ))
                    .bearer_auth(&self.config.access_token)
                    .header("Accept", "application/json")
                    .form(&params)
                    .send()?,
                "order submission",
            )?,
            "order preview",
        )?;
        validate_order_preview(&preview)?;

        params.retain(|(key, _)| key != "preview");
        params.push(("preview".to_string(), "false".to_string()));
        let response = decode_order_response(
            checked(
                self.client
                    .post(format!(
                        "{}/accounts/{}/orders",
                        self.config.base_url.trim_end_matches('/'),
                        self.config.account_id
                    ))
                    .bearer_auth(&self.config.access_token)
                    .header("Accept", "application/json")
                    .form(&params)
                    .send()?,
                "order submission",
            )?,
            "order submission",
        )?;
        validate_submitted_order_response(&response)?;
        Ok(response
            .order
            .as_ref()
            .context("Tradier submission response omitted order")?
            .id
            .context("Tradier submission response omitted order id")?
            .to_string())
    }

    fn modify(&self, order: &Order) -> Result<()> {
        let id = order
            .brokerage_id
            .first()
            .context("Tradier update requires a brokerage order id")?;
        let update_type = match order.order_type {
            OrderType::ComboMarket => "market",
            OrderType::ComboLimit if order.limit_price.unwrap_or_default().is_zero() => "even",
            OrderType::ComboLimit if order.quantity < Decimal::ZERO => "credit",
            OrderType::ComboLimit => "debit",
            other => order_type(other)?,
        };
        let mut params = vec![
            ("type", update_type.to_string()),
            ("duration", duration(&order.time_in_force)?.to_string()),
        ];
        if let Some(price) = order.limit_price {
            params.push(("price", price.to_string()));
        }
        if let Some(stop) = order.stop_price {
            params.push(("stop", stop.to_string()));
        }
        let response: OrderResponse = checked(
            self.client
                .put(format!(
                    "{}/accounts/{}/orders/{id}",
                    self.config.base_url.trim_end_matches('/'),
                    self.config.account_id
                ))
                .bearer_auth(&self.config.access_token)
                .header("Accept", "application/json")
                .form(&params)
                .send()?,
            "order update",
        )?
        .json()?;
        validate_submitted_order_response(&response)
    }

    fn cancel(&self, order: &Order) -> Result<()> {
        let id = order
            .brokerage_id
            .first()
            .context("Tradier cancellation requires a brokerage order id")?;
        let response: OrderResponse = checked(
            self.client
                .delete(format!(
                    "{}/accounts/{}/orders/{id}",
                    self.config.base_url.trim_end_matches('/'),
                    self.config.account_id
                ))
                .bearer_auth(&self.config.access_token)
                .header("Accept", "application/json")
                .send()?,
            "order cancellation",
        )?
        .json()?;
        validate_submitted_order_response(&response)
    }
}

impl Brokerage for TradierBrokerage {
    fn name(&self) -> &str {
        "Tradier"
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn connect(&mut self) -> rlean_core::Result<()> {
        self.balance()?;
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
        match self.submit(&order) {
            Ok(id) => Ok(BrokerageOrderSubmission::Accepted(vec![id])),
            Err(error) if is_terminal_submission_error(&error) => {
                Ok(BrokerageOrderSubmission::Rejected(error.to_string()))
            }
            Err(error) => Err(rlean_core::LeanError::Anyhow(error)),
        }
    }

    fn update_order(&mut self, order: &Order) -> rlean_core::Result<bool> {
        self.modify(order)?;
        Ok(true)
    }

    fn cancel_order(&mut self, order: &Order) -> rlean_core::Result<bool> {
        self.cancel(order)?;
        Ok(true)
    }

    fn get_open_orders(&self) -> Vec<Order> {
        self.orders()
            .unwrap_or_else(|error| {
                tracing::error!(%error, "Tradier open-order query failed");
                Vec::new()
            })
            .into_iter()
            .filter(|order| status(&order.status).is_open())
            .filter_map(to_order)
            .collect()
    }

    fn get_account_orders(&self) -> Vec<Order> {
        self.orders()
            .unwrap_or_else(|error| {
                tracing::error!(%error, "Tradier account-order query failed");
                Vec::new()
            })
            .into_iter()
            .filter_map(to_order)
            .collect()
    }

    fn get_cash_balance(&self) -> Vec<(String, Decimal)> {
        self.balance()
            .map(|balance| vec![("USD".to_string(), decimal(balance.total_cash))])
            .unwrap_or_else(|error| {
                tracing::error!(%error, "Tradier balance query failed");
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
        let positions = self.positions().unwrap_or_else(|error| {
            tracing::error!(%error, "Tradier positions query failed");
            Vec::new()
        });
        let symbols = positions
            .iter()
            .map(|position| position.symbol.clone())
            .collect::<Vec<_>>();
        let prices = self.quotes(&symbols).unwrap_or_default();
        positions
            .into_iter()
            .map(|position| {
                let symbol = parse_symbol(&position.symbol)
                    .unwrap_or_else(|| Symbol::create_equity(&position.symbol, &Market::usa()));
                let multiplier = if matches!(
                    symbol.security_type(),
                    SecurityType::Option | SecurityType::IndexOption
                ) {
                    Decimal::from(100)
                } else {
                    Decimal::ONE
                };
                let average_price = if position.quantity.is_zero() {
                    Decimal::ZERO
                } else {
                    decimal(position.cost_basis).abs() / position.quantity.abs() / multiplier
                };
                BrokerageHolding {
                    symbol,
                    quantity: position.quantity,
                    average_price,
                    market_price: prices
                        .get(&position.symbol.to_ascii_uppercase())
                        .copied()
                        .unwrap_or_default(),
                }
            })
            .collect()
    }
}

fn order_params(
    order: &Order,
    positions: &HashMap<String, Decimal>,
) -> Result<Vec<(String, String)>> {
    if order.quantity.is_zero() {
        bail!("Tradier order quantity cannot be zero");
    }
    if matches!(
        order.order_type,
        OrderType::ComboMarket | OrderType::ComboLimit | OrderType::ComboLegLimit
    ) {
        return multileg_order_params(order, positions);
    }
    let position = positions
        .get(&broker_symbol(&order.symbol).to_ascii_uppercase())
        .copied()
        .unwrap_or_default();
    let buy = order.quantity > Decimal::ZERO;
    let (class, symbol, option_symbol, side) = match order.symbol.security_type() {
        SecurityType::Equity => {
            let side = if buy {
                if position < Decimal::ZERO {
                    "buy_to_cover"
                } else {
                    "buy"
                }
            } else if position > Decimal::ZERO {
                "sell"
            } else {
                "sell_short"
            };
            (
                "equity",
                order.symbol.permtick.to_ascii_uppercase(),
                None,
                side,
            )
        }
        SecurityType::Option | SecurityType::IndexOption => {
            let option = order
                .symbol
                .option_symbol_id()
                .context("Tradier option is missing contract metadata")?;
            let root = option.underlying.permtick.to_ascii_uppercase();
            let contract = format_option_ticker(&root, option.strike, option.expiry, option.right);
            let side = if buy {
                if position < Decimal::ZERO {
                    "buy_to_close"
                } else {
                    "buy_to_open"
                }
            } else if position > Decimal::ZERO {
                "sell_to_close"
            } else {
                "sell_to_open"
            };
            ("option", root, Some(contract), side)
        }
        other => bail!("Tradier does not support {other:?} execution"),
    };
    let mut params = vec![
        ("class".to_string(), class.to_string()),
        ("symbol".to_string(), symbol),
        ("side".to_string(), side.to_string()),
        ("quantity".to_string(), order.quantity.abs().to_string()),
        (
            "type".to_string(),
            order_type(order.order_type)?.to_string(),
        ),
        (
            "duration".to_string(),
            duration(&order.time_in_force)?.to_string(),
        ),
    ];
    if let Some(option_symbol) = option_symbol {
        params.push(("option_symbol".to_string(), option_symbol));
    }
    if let Some(price) = order.limit_price {
        params.push(("price".to_string(), price.to_string()));
    }
    if let Some(stop) = order.stop_price {
        params.push(("stop".to_string(), stop.to_string()));
    }
    if !order.tag.is_empty() {
        params.push(("tag".to_string(), order.tag.clone()));
    }
    Ok(params)
}

fn multileg_order_params(
    order: &Order,
    positions: &HashMap<String, Decimal>,
) -> Result<Vec<(String, String)>> {
    if !(2..=4).contains(&order.combo_legs.len()) {
        bail!("Tradier multileg orders require 2 to 4 legs");
    }
    if order.order_type == OrderType::ComboLegLimit {
        bail!("Tradier does not support independent per-leg limit prices on multileg orders");
    }

    let mut underlying: Option<String> = None;
    let mut expiry = None;
    let mut params = vec![
        ("class".to_string(), "multileg".to_string()),
        (
            "duration".to_string(),
            duration(&order.time_in_force)?.to_string(),
        ),
    ];
    let group_quantity = order.quantity.abs();
    for (index, leg) in order.combo_legs.iter().enumerate() {
        if leg.quantity.is_zero() || leg.quantity.fract() != Decimal::ZERO {
            bail!("Tradier multileg ratios must be non-zero whole contracts");
        }
        let option = leg
            .symbol
            .option_symbol_id()
            .context("Tradier multileg orders may contain only option contracts")?;
        let leg_underlying = option.underlying.permtick.to_ascii_uppercase();
        if underlying
            .as_ref()
            .is_some_and(|value| value != &leg_underlying)
        {
            bail!("Tradier multileg option legs must share one underlying");
        }
        if expiry.is_some_and(|value| value != option.expiry) {
            bail!("Tradier multileg option legs must share one expiration");
        }
        underlying = Some(leg_underlying.clone());
        expiry = Some(option.expiry);

        // The listed OCC root can differ from the priced underlying. SPXW
        // contracts, for example, carry SPX as their underlying SID but must
        // be sent to Tradier with the SPXW wire symbol stored in Symbol.value.
        let contract = broker_symbol(&leg.symbol);
        let signed_quantity = leg.quantity * group_quantity;
        let position = positions
            .get(&contract.to_ascii_uppercase())
            .copied()
            .unwrap_or_default();
        let side = option_side(signed_quantity, position);
        params.push((format!("option_symbol[{index}]"), contract));
        params.push((format!("side[{index}]"), side.to_string()));
        params.push((
            format!("quantity[{index}]"),
            signed_quantity.abs().to_string(),
        ));
    }
    params.push((
        "symbol".to_string(),
        underlying.context("missing underlying")?,
    ));
    match order.order_type {
        OrderType::ComboMarket => params.push(("type".to_string(), "market".to_string())),
        OrderType::ComboLimit => {
            let limit = order
                .limit_price
                .context("Tradier combo limit order requires a net limit price")?;
            let order_type = if limit.is_zero() {
                "even"
            } else if order.quantity < Decimal::ZERO {
                "credit"
            } else {
                "debit"
            };
            params.push(("type".to_string(), order_type.to_string()));
            if !limit.is_zero() {
                params.push(("price".to_string(), limit.abs().to_string()));
            }
        }
        _ => unreachable!("combo type checked above"),
    }
    if !order.tag.is_empty() {
        params.push(("tag".to_string(), order.tag.clone()));
    }
    Ok(params)
}

fn option_side(quantity: Decimal, position: Decimal) -> &'static str {
    if quantity > Decimal::ZERO {
        if position < Decimal::ZERO {
            "buy_to_close"
        } else {
            "buy_to_open"
        }
    } else if position > Decimal::ZERO {
        "sell_to_close"
    } else {
        "sell_to_open"
    }
}

fn order_type(value: OrderType) -> Result<&'static str> {
    match value {
        OrderType::Market => Ok("market"),
        OrderType::Limit => Ok("limit"),
        OrderType::StopMarket => Ok("stop"),
        OrderType::StopLimit => Ok("stop_limit"),
        other => bail!("Tradier does not support {other:?} orders"),
    }
}

fn duration(value: &TimeInForce) -> Result<&'static str> {
    match value {
        TimeInForce::Day => Ok("day"),
        TimeInForce::GoodTilCanceled => Ok("gtc"),
        other => bail!("Tradier does not support {other:?} time in force"),
    }
}

fn checked(response: Response, operation: &str) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().unwrap_or_default();
    bail!("Tradier {operation} failed with HTTP {status}: {body}")
}

fn decode_order_response(response: Response, operation: &str) -> Result<OrderResponse> {
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("<missing>")
        .to_string();
    let body = response
        .text()
        .with_context(|| format!("read Tradier {operation} response body"))?;
    serde_json::from_str(&body).with_context(|| {
        format!(
            "decode Tradier {operation} response: HTTP {status}, content-type={content_type}, body={}",
            response_body_excerpt(&body)
        )
    })
}

fn response_body_excerpt(body: &str) -> String {
    const MAX_CHARS: usize = 2_048;
    let mut excerpt = body
        .chars()
        .take(MAX_CHARS)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    if body.chars().count() > MAX_CHARS {
        excerpt.push_str("...<truncated>");
    }
    excerpt
}

fn is_terminal_submission_error(error: &anyhow::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("rejected")
        || message.contains("failed with http 400")
        || message.contains("failed with http 401")
        || message.contains("failed with http 403")
        || message.contains("does not support")
        || message.contains("require")
}

fn validate_order_preview(response: &OrderResponse) -> Result<()> {
    let errors = response.error_messages();
    if !errors.is_empty() {
        bail!("Tradier order rejected: {}", errors.join("; "));
    }
    let Some(order) = response.order.as_ref() else {
        bail!("Tradier order preview response omitted order");
    };
    if order.result != Some(true) || !order.status.eq_ignore_ascii_case("ok") {
        bail!("Tradier rejected the order preview");
    }
    Ok(())
}

fn validate_submitted_order_response(response: &OrderResponse) -> Result<()> {
    let errors = response.error_messages();
    if !errors.is_empty() {
        bail!("Tradier order rejected: {}", errors.join("; "));
    }
    let Some(order) = response.order.as_ref() else {
        bail!("Tradier submission response omitted order");
    };
    if order.id.unwrap_or_default() <= 0 || order.status.eq_ignore_ascii_case("rejected") {
        bail!("Tradier rejected the order");
    }
    Ok(())
}

fn status(value: &str) -> OrderStatus {
    match value.to_ascii_lowercase().as_str() {
        "filled" => OrderStatus::Filled,
        "partially_filled" => OrderStatus::PartiallyFilled,
        "canceled" | "cancelled" | "expired" => OrderStatus::Canceled,
        "rejected" => OrderStatus::Invalid,
        _ => OrderStatus::Submitted,
    }
}

fn to_order(raw: TradierOrder) -> Option<Order> {
    if raw.class.eq_ignore_ascii_case("multileg") {
        return to_multileg_order(raw);
    }
    let ticker = raw
        .option_symbol
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(&raw.symbol);
    let symbol =
        parse_symbol(ticker).unwrap_or_else(|| Symbol::create_equity(ticker, &Market::usa()));
    let sign = if matches!(
        raw.side.as_str(),
        "buy" | "buy_to_cover" | "buy_to_open" | "buy_to_close"
    ) {
        Decimal::ONE
    } else {
        -Decimal::ONE
    };
    let mut order = Order::market(raw.id, symbol, raw.quantity * sign, DateTime::now(), "");
    order.brokerage_id = vec![raw.id.to_string()];
    order.order_type = match raw.order_type.as_str() {
        "market" => OrderType::Market,
        "limit" => OrderType::Limit,
        "stop" => OrderType::StopMarket,
        "stop_limit" => OrderType::StopLimit,
        _ => return None,
    };
    order.status = status(&raw.status);
    order.filled_quantity = decimal(raw.exec_quantity) * sign;
    order.average_fill_price = decimal(raw.avg_fill_price);
    order.brokerage_fee = decimal(raw.commission) + decimal(raw.fees);
    order.limit_price = (raw.price > 0.0).then(|| decimal(raw.price));
    order.stop_price = (raw.stop_price > 0.0).then(|| decimal(raw.stop_price));
    Some(order)
}

fn to_multileg_order(raw: TradierOrder) -> Option<Order> {
    let raw_legs: Vec<TradierOrderLeg> = normalize_collection(raw.leg.clone(), "leg").ok()?;
    if raw_legs.is_empty() {
        return None;
    }
    let parent_sign = if raw.order_type.eq_ignore_ascii_case("credit") {
        -Decimal::ONE
    } else {
        Decimal::ONE
    };
    // Tradier reports a multileg parent's quantity as the sum of all leg
    // contracts (two 8-contract legs => parent quantity 16), not the number of
    // spread groups. Recover the group quantity from the common leg divisor.
    let group_quantity = decimal_quantity_gcd(raw_legs.iter().map(|leg| leg.quantity))
        .filter(|quantity| !quantity.is_zero())
        .unwrap_or_else(|| raw.quantity.max(Decimal::ONE));
    let mut combo_legs = Vec::with_capacity(raw_legs.len());
    let mut combo_leg_fills = Vec::with_capacity(raw_legs.len());
    for (index, leg) in raw_legs.iter().enumerate() {
        let symbol = parse_symbol(&leg.option_symbol)?;
        let sign = side_sign(&leg.side);
        let ratio = if group_quantity.is_zero() {
            leg.quantity * sign
        } else {
            leg.quantity * sign / group_quantity
        };
        combo_legs.push(OrderLeg::new(
            symbol.clone(),
            ratio,
            leg.id.unwrap_or(index as i64),
        ));
        combo_leg_fills.push(OrderLegFill {
            symbol,
            cumulative_filled_quantity: decimal(leg.exec_quantity) * sign,
            average_fill_price: decimal(leg.avg_fill_price),
        });
    }
    let symbol = combo_legs.first()?.symbol.clone();
    let mut order = Order::market(
        raw.id,
        symbol,
        group_quantity * parent_sign,
        DateTime::now(),
        &raw.tag,
    );
    order.brokerage_id = vec![raw.id.to_string()];
    order.order_type = if raw.order_type.eq_ignore_ascii_case("market") {
        OrderType::ComboMarket
    } else {
        OrderType::ComboLimit
    };
    order.status = status(&raw.status);
    // Parent exec_quantity has the same summed-leg semantics. Derive completed
    // spread groups from the least-filled normalized leg instead.
    let completed_groups = raw_legs
        .iter()
        .zip(combo_legs.iter())
        .filter(|(_, leg)| !leg.quantity.is_zero())
        .map(|(raw_leg, leg)| decimal(raw_leg.exec_quantity) / leg.quantity.abs())
        .min()
        .unwrap_or_default();
    order.filled_quantity = completed_groups * parent_sign;
    // Tradier's sandbox can report a credit combo's aggregate fill with a
    // negative sign (for example, -2.00 for a $2.00 credit), while rlean's
    // combo execution contract uses the positive executable net price for
    // both debit and credit parents; the parent quantity carries direction.
    // Normalize at the brokerage boundary so tickets, stop logic, and paper
    // execution all observe the same convention.
    order.average_fill_price = decimal(raw.avg_fill_price).abs();
    order.brokerage_fee = decimal(raw.commission) + decimal(raw.fees);
    order.limit_price = (raw.price > 0.0).then(|| decimal(raw.price));
    order.combo_legs = combo_legs;
    order.combo_leg_fills = combo_leg_fills;
    Some(order)
}

fn decimal_quantity_gcd(values: impl Iterator<Item = Decimal>) -> Option<Decimal> {
    fn gcd(mut left: i64, mut right: i64) -> i64 {
        while right != 0 {
            let remainder = left % right;
            left = right;
            right = remainder;
        }
        left.abs()
    }
    values
        .filter_map(|value| value.abs().to_i64())
        .filter(|value| *value > 0)
        .reduce(gcd)
        .map(Decimal::from)
}

fn side_sign(side: &str) -> Decimal {
    if matches!(
        side.to_ascii_lowercase().as_str(),
        "buy" | "buy_to_cover" | "buy_to_open" | "buy_to_close"
    ) {
        Decimal::ONE
    } else {
        -Decimal::ONE
    }
}

fn broker_symbol(symbol: &Symbol) -> String {
    if symbol.option_symbol_id().is_some() {
        // Contract value is the canonical OSI wire symbol and preserves a
        // listed root that differs from the priced underlying (SPXW vs SPX).
        symbol.value().trim().to_ascii_uppercase()
    } else {
        symbol.permtick.to_ascii_uppercase()
    }
}

fn parse_symbol(value: &str) -> Option<Symbol> {
    let value = value.trim().to_ascii_uppercase();
    let suffix_start = value.len().checked_sub(15)?;
    let root = &value[..suffix_start];
    let suffix = &value[suffix_start..];
    if root.is_empty()
        || !suffix[..6].chars().all(|c| c.is_ascii_digit())
        || !suffix[7..].chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let expiry = NaiveDate::parse_from_str(&suffix[..6], "%y%m%d").ok()?;
    let right = match &suffix[6..7] {
        "C" => OptionRight::Call,
        "P" => OptionRight::Put,
        _ => return None,
    };
    let strike = Decimal::from_i128_with_scale(suffix[7..].parse().ok()?, 3).normalize();
    if matches!(
        root,
        "SPX" | "NDX" | "VIX" | "RUT" | "RUTW" | "SPXW" | "VIXW" | "NDXP" | "NQX"
    ) {
        let underlying_root = match root {
            "SPXW" => "SPX",
            "RUTW" => "RUT",
            "VIXW" => "VIX",
            "NDXP" => "NDX",
            other => other,
        };
        Some(Symbol::create_index_option_osi_with_ticker(
            Symbol::create_index(underlying_root, &Market::usa()),
            root,
            strike,
            expiry,
            right,
            OptionStyle::European,
            &Market::usa(),
        ))
    } else {
        Some(Symbol::create_option_osi(
            Symbol::create_equity(root, &Market::usa()),
            strike,
            expiry,
            right,
            OptionStyle::American,
            &Market::usa(),
        ))
    }
}

fn decimal(value: f64) -> Decimal {
    Decimal::from_f64(value).unwrap_or_default()
}
fn positive_decimal(value: f64) -> Option<Decimal> {
    Decimal::from_f64(value).filter(|value| *value > Decimal::ZERO)
}

fn normalize_collection<T: DeserializeOwned>(value: Option<Value>, field: &str) -> Result<Vec<T>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null()
        || value
            .as_str()
            .is_some_and(|value| value.eq_ignore_ascii_case("null"))
    {
        return Ok(Vec::new());
    }
    if let Some(items) = value.get(field) {
        if items.is_array() {
            return Ok(serde_json::from_value(items.clone())?);
        }
        return Ok(vec![serde_json::from_value(items.clone())?]);
    }
    if value.is_array() {
        return Ok(serde_json::from_value(value)?);
    }
    Ok(vec![serde_json::from_value(value)?])
}

fn decimal_from_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Decimal, D::Error> {
    let value = Value::deserialize(deserializer)?;
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_f64().map(|value| value.to_string()))
        .ok_or_else(|| serde::de::Error::custom("invalid decimal"))?
        .parse()
        .map_err(serde::de::Error::custom)
}

fn null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct PositionsResponse {
    positions: Option<Value>,
}
#[derive(Deserialize)]
struct OrdersResponse {
    orders: Option<Value>,
}
#[derive(Deserialize)]
struct BalanceResponse {
    balances: TradierBalance,
}
#[derive(Deserialize)]
struct TradierBalance {
    #[serde(default)]
    total_cash: f64,
}
#[derive(Deserialize)]
struct QuotesResponse {
    quotes: Option<QuoteContainer>,
}
#[derive(Deserialize)]
struct QuoteContainer {
    quote: Value,
}
#[derive(Deserialize)]
struct TradierQuote {
    symbol: String,
    #[serde(default, deserialize_with = "null_default")]
    last: f64,
    #[serde(default, deserialize_with = "null_default")]
    bid: f64,
    #[serde(default, deserialize_with = "null_default")]
    ask: f64,
}
#[derive(Deserialize)]
struct TradierPosition {
    symbol: String,
    #[serde(deserialize_with = "decimal_from_value")]
    quantity: Decimal,
    #[serde(default)]
    cost_basis: f64,
}
#[derive(Deserialize)]
struct TradierOrder {
    id: i64,
    #[serde(rename = "type")]
    order_type: String,
    #[serde(default)]
    class: String,
    symbol: String,
    #[serde(default)]
    option_symbol: Option<String>,
    #[serde(default)]
    side: String,
    #[serde(default, deserialize_with = "null_default")]
    quantity: Decimal,
    status: String,
    #[serde(default, deserialize_with = "null_default")]
    price: f64,
    #[serde(default, alias = "stop", deserialize_with = "null_default")]
    stop_price: f64,
    #[serde(default, deserialize_with = "null_default")]
    avg_fill_price: f64,
    #[serde(default, deserialize_with = "null_default")]
    exec_quantity: f64,
    #[serde(default, deserialize_with = "null_default")]
    commission: f64,
    #[serde(default, deserialize_with = "null_default")]
    fees: f64,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    leg: Option<Value>,
}

#[derive(Deserialize)]
struct TradierOrderLeg {
    #[serde(default)]
    id: Option<i64>,
    option_symbol: String,
    side: String,
    #[serde(default, deserialize_with = "null_default")]
    quantity: Decimal,
    #[serde(default, deserialize_with = "null_default")]
    avg_fill_price: f64,
    #[serde(default, deserialize_with = "null_default")]
    exec_quantity: f64,
}
#[derive(Deserialize)]
struct OrderResponse {
    #[serde(default)]
    order: Option<OrderResponseOrder>,
    #[serde(default)]
    errors: Option<TradierErrors>,
}

impl OrderResponse {
    fn error_messages(&self) -> Vec<String> {
        let Some(errors) = &self.errors else {
            return Vec::new();
        };
        match &errors.error {
            Value::String(message) => vec![message.clone()],
            Value::Array(messages) => messages
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Value::Null => Vec::new(),
            other => vec![other.to_string()],
        }
    }
}
#[derive(Deserialize)]
struct OrderResponseOrder {
    #[serde(default)]
    id: Option<i64>,
    status: String,
    #[serde(default)]
    result: Option<bool>,
}
#[derive(Deserialize)]
struct TradierErrors {
    #[serde(default)]
    error: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rlean_orders::OrderLeg;
    use rust_decimal_macros::dec;

    fn spxw(strike: Decimal, right: OptionRight) -> Symbol {
        Symbol::create_index_option_osi_with_ticker(
            Symbol::create_index("SPX", &Market::usa()),
            "SPXW",
            strike,
            NaiveDate::from_ymd_opt(2026, 8, 28).unwrap(),
            right,
            OptionStyle::European,
            &Market::usa(),
        )
    }

    #[test]
    fn equity_close_uses_sell_side() {
        let order = Order::market(
            1,
            Symbol::create_equity("SPY", &Market::usa()),
            dec!(-10),
            DateTime::now(),
            "",
        );
        let positions = HashMap::from([("SPY".to_string(), dec!(20))]);
        let params = order_params(&order, &positions).unwrap();
        assert!(params.contains(&("side".to_string(), "sell".to_string())));
        assert!(params.contains(&("duration".to_string(), "gtc".to_string())));
    }

    #[test]
    fn spxw_credit_vertical_serializes_as_atomic_multileg() {
        let short = spxw(dec!(6500), OptionRight::Put);
        let long = spxw(dec!(6490), OptionRight::Put);
        let mut order = Order::limit(
            7,
            short.clone(),
            dec!(-2),
            dec!(1.35),
            DateTime::now(),
            "oa-entry",
        );
        order.order_type = OrderType::ComboLimit;
        order.time_in_force = TimeInForce::Day;
        order.combo_legs = vec![
            OrderLeg::new(short, dec!(-1), 71),
            OrderLeg::new(long, dec!(1), 72),
        ];

        let params = order_params(&order, &HashMap::new()).unwrap();
        assert!(params.contains(&("class".to_string(), "multileg".to_string())));
        assert!(params.contains(&("symbol".to_string(), "SPX".to_string())));
        assert!(params.contains(&("type".to_string(), "credit".to_string())));
        assert!(params.contains(&("price".to_string(), "1.35".to_string())));
        assert!(params.contains(&("side[0]".to_string(), "sell_to_open".to_string())));
        assert!(params.contains(&("quantity[0]".to_string(), "2".to_string())));
        assert!(params.contains(&("side[1]".to_string(), "buy_to_open".to_string())));
        assert!(params.contains(&("quantity[1]".to_string(), "2".to_string())));
        assert!(params.contains(&(
            "option_symbol[0]".to_string(),
            "SPXW260828P06500000".to_string()
        )));
        assert!(params.contains(&(
            "option_symbol[1]".to_string(),
            "SPXW260828P06490000".to_string()
        )));
    }

    #[test]
    fn parses_http_200_tradier_error_body() {
        let response: OrderResponse =
            serde_json::from_str(r#"{"errors":{"error":"Undefined symbol: SPX260901C07645000"}}"#)
                .unwrap();
        let error = validate_order_preview(&response).unwrap_err().to_string();
        assert_eq!(
            error,
            "Tradier order rejected: Undefined symbol: SPX260901C07645000"
        );
    }

    #[test]
    fn multileg_close_sides_follow_each_contract_position() {
        let short = spxw(dec!(6500), OptionRight::Call);
        let long = spxw(dec!(6510), OptionRight::Call);
        let short_ticker = broker_symbol(&short);
        let long_ticker = broker_symbol(&long);
        let mut order = Order::limit(
            8,
            short.clone(),
            dec!(1),
            dec!(0.50),
            DateTime::now(),
            "oa-exit",
        );
        order.order_type = OrderType::ComboLimit;
        order.time_in_force = TimeInForce::Day;
        order.combo_legs = vec![
            OrderLeg::new(short, dec!(1), 81),
            OrderLeg::new(long, dec!(-1), 82),
        ];
        let positions = HashMap::from([(short_ticker, dec!(-1)), (long_ticker, dec!(1))]);

        let params = order_params(&order, &positions).unwrap();
        assert!(params.contains(&("type".to_string(), "debit".to_string())));
        assert!(params.contains(&("side[0]".to_string(), "buy_to_close".to_string())));
        assert!(params.contains(&("side[1]".to_string(), "sell_to_close".to_string())));
    }

    #[test]
    fn parses_multileg_parent_and_cumulative_leg_fills() {
        let raw: TradierOrder = serde_json::from_value(serde_json::json!({
            "id": 9001,
            "class": "multileg",
            "type": "credit",
            "symbol": "SPXW",
            "quantity": "4",
            "status": "filled",
            "price": 1.35,
            "avg_fill_price": 1.40,
            "exec_quantity": 4,
            "commission": 0.20,
            "fees": 0.08,
            "tag": "oa-entry",
            "leg": [
                {
                    "id": 1,
                    "option_symbol": "SPXW260828P06500000",
                    "side": "sell_to_open",
                    "quantity": "2",
                    "exec_quantity": 2,
                    "avg_fill_price": 4.25
                },
                {
                    "id": 2,
                    "option_symbol": "SPXW260828P06490000",
                    "side": "buy_to_open",
                    "quantity": "2",
                    "exec_quantity": 2,
                    "avg_fill_price": 2.85
                }
            ]
        }))
        .unwrap();

        let order = to_order(raw).unwrap();
        assert_eq!(order.order_type, OrderType::ComboLimit);
        assert_eq!(order.quantity, dec!(-2));
        assert_eq!(order.filled_quantity, dec!(-2));
        assert_eq!(order.average_fill_price, dec!(1.40));
        assert_eq!(order.combo_legs.len(), 2);
        assert_eq!(order.combo_legs[0].quantity, dec!(-1));
        assert_eq!(order.combo_legs[1].quantity, dec!(1));
        assert_eq!(
            order.combo_leg_fills[0].cumulative_filled_quantity,
            dec!(-2)
        );
        assert_eq!(order.combo_leg_fills[1].cumulative_filled_quantity, dec!(2));
        assert_eq!(order.brokerage_fee, dec!(0.28));
    }

    #[test]
    fn normalizes_signed_tradier_credit_fill_to_positive_net_price() {
        let raw: TradierOrder = serde_json::from_value(serde_json::json!({
            "id": 9002,
            "class": "multileg",
            "type": "credit",
            "symbol": "SPX",
            "quantity": "16",
            "status": "filled",
            "price": 1.70,
            "avg_fill_price": -2.00,
            "exec_quantity": 16,
            "leg": [
                {
                    "id": 1,
                    "option_symbol": "SPXW260828C06500000",
                    "side": "sell_to_open",
                    "quantity": "8",
                    "exec_quantity": 8,
                    "avg_fill_price": 2.50
                },
                {
                    "id": 2,
                    "option_symbol": "SPXW260828C06525000",
                    "side": "buy_to_open",
                    "quantity": "8",
                    "exec_quantity": 8,
                    "avg_fill_price": 0.50
                }
            ]
        }))
        .unwrap();

        let order = to_order(raw).unwrap();
        assert_eq!(order.quantity, dec!(-8));
        assert_eq!(order.filled_quantity, dec!(-8));
        assert_eq!(order.average_fill_price, dec!(2.00));
    }

    #[test]
    fn parsed_spxw_leg_matches_engine_symbol_with_spx_underlying() {
        let engine_symbol = spxw(dec!(6500), OptionRight::Call);
        let broker_symbol = parse_symbol("SPXW260828C06500000").unwrap();
        assert_eq!(broker_symbol, engine_symbol);
        assert_eq!(broker_symbol.underlying().unwrap().permtick(), "SPX");
    }
}
