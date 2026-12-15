use std::time::{Duration, Instant};

use chrono::Utc;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const BASEVAULT_BASE_URL_KEY: &str = "basevault_base_url";
pub const BASEVAULT_API_KEY_KEY: &str = "basevault_api_key";
pub const USD_NANOS_PER_USDC_RAW: i64 = 1_000;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const RESERVE_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct Credentials {
    pub base_url: String,
    pub api_key: String,
}

#[derive(Debug)]
pub enum BaseVaultError {
    NotConfigured,
    Rejected {
        status: u16,
        code: String,
        message: String,
    },
    Unavailable(String),
}

impl BaseVaultError {
    pub fn is_client_rejection(&self) -> bool {
        matches!(self, Self::Rejected { status, .. } if (400..500).contains(status) && *status != 408 && *status != 429)
    }

    pub fn message(&self) -> String {
        match self {
            Self::NotConfigured => "BaseVault settlement is not configured".to_string(),
            Self::Rejected { code, message, .. } => format!("{code}: {message}"),
            Self::Unavailable(msg) => msg.clone(),
        }
    }
}

#[derive(Clone)]
pub struct BaseVaultClient {
    http: Client,
    base_url: String,
    api_key: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: Option<ErrorDetail>,
}

#[derive(Deserialize)]
struct ErrorDetail {
    code: Option<String>,
    message: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HealthResponse {
    pub ok: bool,
    pub enabled: bool,
    pub chain_id: i64,
    pub withdraw_signing_enabled: bool,
    pub relay_enabled: bool,
    pub cctp_enabled: bool,
    #[serde(default)]
    pub hot_cold_cap_enabled: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PublicDepositRail {
    pub rail: String,
    pub name: String,
    pub short_name: String,
    pub chain_id: i64,
    pub cctp_domain: i64,
    pub usdc_address: String,
    pub explorer_url: String,
    pub is_base: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PublicWithdrawalRail {
    pub rail: String,
    pub name: String,
    pub short_name: String,
    pub chain_id: i64,
    pub cctp_domain: i64,
    pub usdc_address: String,
    pub explorer_url: String,
    pub is_cctp: bool,
    pub enabled: bool,
    pub estimated_seconds: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RailsResponse {
    pub deposit_rails: Vec<PublicDepositRail>,
    pub withdrawal_rails: Vec<PublicWithdrawalRail>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DepositSlotView {
    pub slot_id: String,
    pub slot_hex: String,
    pub deposit_address: String,
    pub deposit_router_address: String,
    pub total_observed_cumulative_raw: i64,
    pub total_unswept_usdc_raw: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DepositRailSyncState {
    pub rail: String,
    pub name: String,
    pub short_name: String,
    pub chain_id: i64,
    pub is_base: bool,
    pub swept_usdc_raw: i64,
    pub unswept_usdc_raw: i64,
    pub cumulative_usdc_raw: i64,
    pub previous_observed_raw: i64,
    pub observed_delta_raw: i64,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DepositSlotSyncResult {
    pub slot_id: String,
    pub slot_hex: String,
    pub deposit_address: String,
    pub total_cumulative_usdc_raw: i64,
    pub total_swept_usdc_raw: i64,
    pub total_unswept_usdc_raw: i64,
    pub total_observed_delta_raw: i64,
    pub rails: Vec<DepositRailSyncState>,
    #[serde(default)]
    pub sweep_rails: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CctpQuote {
    pub rail: String,
    pub destination_domain: i64,
    pub amount_usdc_raw: i64,
    pub protocol_fee_bps: i64,
    pub protocol_fee_usdc_raw: i64,
    pub forward_fee_usdc_raw: i64,
    pub estimated_cctp_fee_usdc_raw: i64,
    pub max_fee_usdc_raw: i64,
    pub min_finality_threshold: i64,
    pub estimated_receive_usdc_raw: i64,
    pub min_receive_usdc_raw: i64,
    pub estimated_seconds: i64,
}

#[derive(Serialize)]
pub struct CreateWithdrawalPayload<'a> {
    pub id: &'a str,
    pub rail: &'a str,
    pub mode: &'a str,
    pub recipient: &'a str,
    pub amount_usdc_raw: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BaseVaultWithdrawal {
    pub id: String,
    #[serde(default)]
    pub kind: Option<String>,
    pub rail: String,
    pub mode: String,
    pub recipient: String,
    pub amount_usdc_raw: i64,
    pub status: String,
    pub tx_hash: Option<String>,
    pub last_error: Option<String>,
    pub cctp_dest_tx_hash: Option<String>,
    pub cctp_forward_state: Option<String>,
    #[serde(default)]
    pub voucher: Option<Value>,
}

#[derive(Deserialize, Debug)]
pub struct CreateWithdrawalResponse {
    pub withdrawal: BaseVaultWithdrawal,
}

#[derive(Deserialize, Debug)]
pub struct SingleWithdrawalResponse {
    pub withdrawal: BaseVaultWithdrawal,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ReserveCounters {
    pub total_observed_deposits_raw: i64,
    pub total_issued_withdrawals_raw: i64,
    #[serde(default)]
    pub total_rebalanced_to_cold_raw: i64,
    pub expected_onchain_usdc_raw: i64,
    pub total_unswept_usdc_raw: i64,
    pub base_unswept_usdc_raw: i64,
    pub in_flight_cctp_usdc_raw: i64,
    pub tracked_slot_rails: i64,
    pub withdrawal_counts: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OnchainReserve {
    pub vault_usdc_raw: String,
    pub cold_usdc_raw: Option<String>,
    pub hot_exposure_raw: String,
    pub total_onchain_usdc_raw: String,
    pub delta_vs_expected_raw: String,
    pub signer_address: Option<String>,
    pub authority_address: Option<String>,
    pub checked_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ReserveResponse {
    pub enabled: bool,
    pub chain_id: i64,
    pub usdc_address: String,
    pub vault_address: Option<String>,
    pub deposit_router_address: Option<String>,
    pub signer_address: Option<String>,
    pub authority_address: Option<String>,
    pub explorer_url: String,
    pub withdraw_signing_enabled: bool,
    pub relay_enabled: bool,
    pub cctp_enabled: bool,
    #[serde(default)]
    pub hot_cold_cap_enabled: bool,
    pub cold_treasury_address: Option<String>,
    pub hot_float_max_raw: Option<i64>,
    pub hot_float_target_raw: Option<i64>,
    pub deposit_rails: Vec<PublicDepositRail>,
    pub withdrawal_rails: Vec<PublicWithdrawalRail>,
    pub reserve: ReserveCounters,
    pub onchain: Option<OnchainReserve>,
    #[serde(default)]
    pub recent_cctp_sweeps: Vec<Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RelayerChainBalance {
    pub rail: String,
    pub chain_id: i64,
    pub native_balance_wei: Option<String>,
    pub stored_next_nonce: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RelayerStatusResponse {
    pub enabled: bool,
    pub relayer_address: Option<String>,
    #[serde(default)]
    pub balances: Vec<RelayerChainBalance>,
}

#[derive(Serialize, Clone, Debug)]
pub struct WithdrawalAvailability {
    pub asset_id: String,
    pub rail: String,
    pub chain_id: i64,
    pub network_name: String,
    pub asset_symbol: String,
    pub is_cctp: bool,
    pub estimated_seconds: Option<i64>,
    pub available_amount: String,
    pub available_usd_nanos: String,
    pub status: &'static str,
    pub gas_sufficient: Option<bool>,
    pub observed_at: Option<String>,
    pub reason: Option<&'static str>,
    pub cctp_quote: Option<CctpQuote>,
    pub cctp_quote_error: Option<String>,
}

#[derive(Default)]
pub struct ReserveCache {
    fetched_at: Option<Instant>,
    base_url: Option<String>,
    reserve: Option<ReserveResponse>,
}

impl ReserveCache {
    pub fn get(&self, base_url: &str) -> Option<ReserveResponse> {
        let fetched = self.fetched_at?;
        if self.base_url.as_deref() == Some(base_url) && fetched.elapsed() < RESERVE_CACHE_TTL {
            self.reserve.clone()
        } else {
            None
        }
    }

    pub fn set(&mut self, base_url: String, reserve: ReserveResponse) {
        self.fetched_at = Some(Instant::now());
        self.base_url = Some(base_url);
        self.reserve = Some(reserve);
    }

    pub fn invalidate(&mut self) {
        self.fetched_at = None;
        self.base_url = None;
        self.reserve = None;
    }
}

impl BaseVaultClient {
    pub fn new(credentials: &Credentials) -> Result<Self, BaseVaultError> {
        let http = Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|err| BaseVaultError::Unavailable(format!("HTTP client error: {err}")))?;
        Ok(Self {
            http,
            base_url: normalize_base_url(&credentials.base_url),
            api_key: credentials.api_key.clone(),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn health(&self) -> Result<HealthResponse, BaseVaultError> {
        self.get_public("/api/v1/health").await
    }

    pub async fn rails(&self) -> Result<RailsResponse, BaseVaultError> {
        self.get_public("/api/v1/rails").await
    }

    pub async fn reserve(&self) -> Result<ReserveResponse, BaseVaultError> {
        self.get_public("/api/v1/reserve").await
    }

    pub async fn cctp_quote(
        &self,
        rail: &str,
        amount_usdc_raw: i64,
    ) -> Result<CctpQuote, BaseVaultError> {
        let path = format!("/api/v1/cctp/quote?rail={rail}&amount_usdc_raw={amount_usdc_raw}");
        self.get_public(&path).await
    }

    pub async fn relayer_status(&self) -> Result<RelayerStatusResponse, BaseVaultError> {
        self.get_authed("/api/v1/relayer/status").await
    }

    pub async fn get_deposit_slot(&self, slot_id: &str) -> Result<DepositSlotView, BaseVaultError> {
        let path = format!("/api/v1/deposits/{slot_id}");
        self.get_authed(&path).await
    }

    pub async fn sync_deposit_slot(
        &self,
        slot_id: &str,
    ) -> Result<DepositSlotSyncResult, BaseVaultError> {
        let path = format!("/api/v1/deposits/{slot_id}/sync");
        self.post_authed(&path, Option::<&Value>::None).await
    }

    pub async fn create_withdrawal(
        &self,
        payload: &CreateWithdrawalPayload<'_>,
    ) -> Result<CreateWithdrawalResponse, BaseVaultError> {
        self.post_authed("/api/v1/withdrawals", Some(payload)).await
    }

    pub async fn refresh_withdrawal(
        &self,
        id: &str,
    ) -> Result<SingleWithdrawalResponse, BaseVaultError> {
        let path = format!("/api/v1/withdrawals/{id}/refresh");
        self.post_authed(&path, Option::<&Value>::None).await
    }

    pub async fn relayer_tick(&self) -> Result<Value, BaseVaultError> {
        self.post_authed("/api/v1/relayer/tick", Option::<&Value>::None)
            .await
    }

    pub async fn rebalance_treasury(&self) -> Result<Value, BaseVaultError> {
        self.post_authed("/api/v1/treasury/rebalance", Option::<&Value>::None)
            .await
    }

    async fn get_public<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<T, BaseVaultError> {
        let url = format!("{}{path}", self.base_url);
        let response = self.http.get(&url).send().await.map_err(|err| {
            BaseVaultError::Unavailable(format!("BaseVault request failed: {err}"))
        })?;
        decode_response(response).await
    }

    async fn get_authed<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<T, BaseVaultError> {
        let url = format!("{}{path}", self.base_url);
        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|err| {
                BaseVaultError::Unavailable(format!("BaseVault request failed: {err}"))
            })?;
        decode_response(response).await
    }

    async fn post_authed<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: Option<&B>,
    ) -> Result<T, BaseVaultError> {
        let url = format!("{}{path}", self.base_url);
        let mut req = self.http.post(&url).bearer_auth(&self.api_key);
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let response = req.send().await.map_err(|err| {
            BaseVaultError::Unavailable(format!("BaseVault request failed: {err}"))
        })?;
        decode_response(response).await
    }
}

async fn decode_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> Result<T, BaseVaultError> {
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| BaseVaultError::Unavailable(format!("BaseVault read failed: {err}")))?;
    if status.is_success() {
        return serde_json::from_str::<T>(&text).map_err(|err| {
            BaseVaultError::Unavailable(format!("BaseVault JSON decode failed: {err}"))
        });
    }
    let parsed = serde_json::from_str::<ErrorEnvelope>(&text).ok();
    let code = parsed
        .as_ref()
        .and_then(|e| e.error.as_ref())
        .and_then(|e| e.code.clone())
        .unwrap_or_else(|| format!("http_{}", status.as_u16()));
    let message = parsed
        .as_ref()
        .and_then(|e| e.error.as_ref())
        .and_then(|e| e.message.clone())
        .unwrap_or_else(|| {
            if text.trim().is_empty() {
                status
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_string()
            } else {
                text
            }
        });
    if status == StatusCode::BAD_GATEWAY
        || status == StatusCode::SERVICE_UNAVAILABLE
        || status == StatusCode::GATEWAY_TIMEOUT
        || status.is_server_error()
    {
        return Err(BaseVaultError::Unavailable(format!("{code}: {message}")));
    }
    Err(BaseVaultError::Rejected {
        status: status.as_u16(),
        code,
        message,
    })
}

pub fn normalize_base_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

pub fn validate_base_url(raw: &str) -> Result<String, &'static str> {
    let normalized = normalize_base_url(raw);
    if normalized.is_empty() || normalized.len() > 256 || normalized.chars().any(char::is_control) {
        return Err("base_url must be a valid HTTP(S) URL");
    }
    if !(normalized.starts_with("https://") || normalized.starts_with("http://")) {
        return Err("base_url must start with https:// or http://");
    }
    let rest = normalized
        .strip_prefix("https://")
        .or_else(|| normalized.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() || rest.contains(' ') {
        return Err("base_url must include a host");
    }
    Ok(normalized)
}

pub fn rail_to_asset_id(rail: &str) -> Option<&'static str> {
    match rail {
        "base-usdc" => Some("8453-USDC"),
        "arb-usdc" => Some("42161-USDC"),
        "op-usdc" => Some("10-USDC"),
        "polygon-usdc" => Some("137-USDC"),
        "eth-usdc" => Some("1-USDC"),
        "avax-usdc" => Some("43114-USDC"),
        _ => None,
    }
}

pub fn is_cctp_rail(rail: &str) -> bool {
    rail != "base-usdc"
}

pub fn usd_nanos_to_usdc_raw(nanos: i64) -> Result<i64, &'static str> {
    if nanos <= 0 {
        return Err("withdrawal amount must be greater than zero");
    }
    if nanos % USD_NANOS_PER_USDC_RAW != 0 {
        return Err("USDC supports at most 6 decimal places");
    }
    Ok(nanos / USD_NANOS_PER_USDC_RAW)
}

pub fn usdc_raw_to_usd_nanos(raw: i64) -> Result<i64, &'static str> {
    if raw < 0 {
        return Err("USDC raw amount must be non-negative");
    }
    raw.checked_mul(USD_NANOS_PER_USDC_RAW)
        .ok_or("USDC amount overflows USD nanodollars")
}

pub fn format_usdc_raw(raw: i64) -> String {
    let negative = raw < 0;
    let abs = raw.unsigned_abs();
    let whole = abs / 1_000_000;
    let fraction = abs % 1_000_000;
    let sign = if negative { "-" } else { "" };
    format!("{sign}{whole}.{fraction:06}")
}

pub fn compute_immediate_hot_capacity_raw(
    reserve: &ReserveResponse,
    unsubmitted_midas_raw: i64,
) -> Option<i64> {
    let onchain = reserve.onchain.as_ref()?;
    let vault_raw = onchain.vault_usdc_raw.parse::<i64>().ok()?;
    let gross = vault_raw
        .saturating_add(reserve.reserve.base_unswept_usdc_raw.max(0))
        .max(0);
    Some(gross.saturating_sub(unsubmitted_midas_raw.max(0)).max(0))
}

pub struct AvailabilityContext<'a> {
    pub asset_id: &'a str,
    pub rail: &'a str,
    pub chain_id: i64,
    pub network_name: &'a str,
    pub unsubmitted_midas_raw: i64,
    pub cctp_quote: Option<CctpQuote>,
    pub cctp_quote_error: Option<String>,
}

pub fn build_availability_from_reserve(
    ctx: AvailabilityContext<'_>,
    reserve: &ReserveResponse,
) -> WithdrawalAvailability {
    let AvailabilityContext {
        asset_id,
        rail,
        chain_id,
        network_name,
        unsubmitted_midas_raw,
        cctp_quote,
        cctp_quote_error,
    } = ctx;
    let is_cctp = is_cctp_rail(rail);
    let rail_info = reserve
        .withdrawal_rails
        .iter()
        .find(|item| item.rail == rail);
    let estimated_seconds = rail_info.map(|item| item.estimated_seconds);
    let observed_at = Some(Utc::now().to_rfc3339());

    if !reserve.enabled
        || !reserve.withdraw_signing_enabled
        || !reserve.relay_enabled
        || (is_cctp && !reserve.cctp_enabled)
        || !rail_info.is_some_and(|item| item.enabled)
    {
        return WithdrawalAvailability {
            asset_id: asset_id.to_string(),
            rail: rail.to_string(),
            chain_id,
            network_name: network_name.to_string(),
            asset_symbol: "USDC".to_string(),
            is_cctp,
            estimated_seconds,
            available_amount: "0.000000".to_string(),
            available_usd_nanos: "0".to_string(),
            status: "unavailable",
            gas_sufficient: Some(reserve.relay_enabled),
            observed_at,
            reason: Some("not_configured"),
            cctp_quote,
            cctp_quote_error,
        };
    }

    let Some(immediate_raw) = compute_immediate_hot_capacity_raw(reserve, unsubmitted_midas_raw)
    else {
        return WithdrawalAvailability {
            asset_id: asset_id.to_string(),
            rail: rail.to_string(),
            chain_id,
            network_name: network_name.to_string(),
            asset_symbol: "USDC".to_string(),
            is_cctp,
            estimated_seconds,
            available_amount: "0.000000".to_string(),
            available_usd_nanos: "0".to_string(),
            status: "unavailable",
            gas_sufficient: None,
            observed_at,
            reason: Some("rpc_unavailable"),
            cctp_quote,
            cctp_quote_error,
        };
    };

    let available_nanos = immediate_raw.saturating_mul(USD_NANOS_PER_USDC_RAW);
    let ready = immediate_raw > 0;
    WithdrawalAvailability {
        asset_id: asset_id.to_string(),
        rail: rail.to_string(),
        chain_id,
        network_name: network_name.to_string(),
        asset_symbol: "USDC".to_string(),
        is_cctp,
        estimated_seconds,
        available_amount: format_usdc_raw(immediate_raw),
        available_usd_nanos: available_nanos.to_string(),
        status: if ready { "ready" } else { "unavailable" },
        gas_sufficient: Some(true),
        observed_at,
        reason: if ready {
            None
        } else {
            Some("insufficient_liquidity")
        },
        cctp_quote,
        cctp_quote_error,
    }
}

pub fn unavailable_availability(
    asset_id: &str,
    rail: &str,
    chain_id: i64,
    network_name: &str,
    reason: &'static str,
) -> WithdrawalAvailability {
    WithdrawalAvailability {
        asset_id: asset_id.to_string(),
        rail: rail.to_string(),
        chain_id,
        network_name: network_name.to_string(),
        asset_symbol: "USDC".to_string(),
        is_cctp: is_cctp_rail(rail),
        estimated_seconds: None,
        available_amount: "0.000000".to_string(),
        available_usd_nanos: "0".to_string(),
        status: "unavailable",
        gas_sufficient: None,
        observed_at: Some(Utc::now().to_rfc3339()),
        reason: Some(reason),
        cctp_quote: None,
        cctp_quote_error: None,
    }
}
