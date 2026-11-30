use rlean_core::Symbol;
use rlean_data_tables::TradeBar;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

pub fn option_underlying_ticker(canonical: &Symbol) -> String {
    canonical
        .underlying
        .as_deref()
        .map(|underlying| underlying.value.trim().to_ascii_uppercase())
        .filter(|ticker| !ticker.is_empty())
        .unwrap_or_else(|| {
            canonical
                .permtick
                .trim_start_matches('?')
                .to_ascii_uppercase()
        })
}

pub fn underlying_price_from_bars(canonical: &Symbol, bars: &[TradeBar]) -> Decimal {
    let Some(underlying) = canonical.underlying.as_ref() else {
        return dec!(0);
    };
    bars.iter()
        .rev()
        .find(|bar| bar.symbol.id.sid == underlying.id.sid)
        .map(|bar| bar.close)
        .unwrap_or(dec!(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rlean_core::{Market, SymbolOptionsExt};

    #[test]
    fn spxw_chain_requests_spx_as_the_tradier_underlying() {
        let spx = Symbol::create_index("SPX", &Market::usa());
        let spxw = Symbol::create_canonical_option_with_ticker(&spx, "SPXW", &Market::usa());

        assert_eq!(option_underlying_ticker(&spxw), "SPX");
    }

    #[test]
    fn equity_option_chain_keeps_the_underlying_ticker() {
        let spy = Symbol::create_equity("SPY", &Market::usa());
        let option = Symbol::create_canonical_option(&spy, &Market::usa());

        assert_eq!(option_underlying_ticker(&option), "SPY");
    }
}
