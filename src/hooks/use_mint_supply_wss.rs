use base64::Engine;
use dioxus::prelude::*;
use solana_sdk::program_pack::Pack;

use base64::prelude::BASE64_STANDARD;

use crate::gateway::{AccountNotificationParams, GatewayError, GatewayResult};
use crate::hooks::use_wss_subscription;

pub(crate) fn use_mint_supply_wss_provider() {
    let signal = use_mint_supply_signal();
    use_context_provider(|| signal);
}

fn use_mint_supply_signal() -> Signal<GatewayResult<u64>> {
    let mint_address = ore_api::consts::MINT_ADDRESS;

    let data = use_signal(|| Err(GatewayError::AccountNotFound));

    let update_callback = move |notif: &AccountNotificationParams| {
        let data = &notif.result.value.data;
        let data = data.first().ok_or(GatewayError::AccountNotFound)?;
        let data = BASE64_STANDARD
            .decode(data.clone())
            .map_err(|err| anyhow::anyhow!(err))?;

        let mint =
            spl_token::state::Mint::unpack(data.as_slice()).map_err(|err| anyhow::anyhow!(err))?;
        Ok(mint.supply)
    };

    let subscriber = use_wss_subscription(data, update_callback);
    use_effect(move || subscriber.send(mint_address));

    data
}

fn use_mint_supply_wss() -> Signal<GatewayResult<u64>> {
    use_context()
}

/// Circulating supply in base units. Zero until the mint account loads, which
/// is also the base step of the emissions schedule.
pub fn use_circulating_supply() -> Memo<u64> {
    let supply = use_mint_supply_wss();
    use_memo(move || supply().unwrap_or(0))
}
