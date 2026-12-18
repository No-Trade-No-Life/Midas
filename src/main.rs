mod basevault;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use auth_mini_axum::{AuthMiniVerifier, JwksCachePolicy};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use chrono::Utc;
use rand::{RngCore, thread_rng};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Row, Sqlite, SqlitePool, sqlite::SqliteConnectOptions};
use tiny_keccak::{Hasher, Keccak};
use tokio::{
    sync::Mutex,
    time::{self, MissedTickBehavior},
};
use tower_http::{cors::CorsLayer, services::ServeDir};
use uuid::Uuid;

const AUTH_MINI_BASE_URL: &str = "https://auth.ntnl.io";
const AUTH_MINI_AUDIENCE: &str = "midas.ntnl.io";
const ROOT_USER_ID_KEY: &str = "root_user_id";
const USD_LEDGER_UNIT_KEY: &str = "usd_ledger_unit";
const USD_LEDGER_UNIT_NANODOLLARS: &str = "nanodollars";
const USD_NANOS_PER_MICRO: i64 = 1_000;
const MAX_LEGACY_MICROS_FOR_NANO_MIGRATION: i64 = i64::MAX / USD_NANOS_PER_MICRO;
const MIN_LEGACY_MICROS_FOR_NANO_MIGRATION: i64 = i64::MIN / USD_NANOS_PER_MICRO;
const WITHDRAWAL_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
const DEPOSIT_SYNC_INTERVAL: Duration = Duration::from_secs(60);

const USD_LEDGER_COLUMNS: [(&str, &str, &str); 5] = [
    ("ledger_entries", "amount_usd_micros", "amount_usd_nanos"),
    (
        "ledger_entries",
        "balance_delta_usd_micros",
        "balance_delta_usd_nanos",
    ),
    (
        "internal_transfers",
        "amount_usd_micros",
        "amount_usd_nanos",
    ),
    (
        "payment_agreement_charges",
        "amount_usd_micros",
        "amount_usd_nanos",
    ),
    ("withdrawals", "amount_usd_micros", "amount_usd_nanos"),
];

#[derive(Clone, Copy)]
struct BuiltinEvmNetwork {
    chain_id: i64,
    name: &'static str,
    rpc_url: &'static str,
    enabled: bool,
}

#[derive(Clone, Copy)]
struct BuiltinAsset {
    id: &'static str,
    chain_id: i64,
    symbol: &'static str,
    contract_address: &'static str,
    token_decimals: u8,
    rail: Option<&'static str>,
    default_deposit_enabled: bool,
    default_withdrawal_enabled: bool,
}

const BUILTIN_EVM_NETWORKS: [BuiltinEvmNetwork; 7] = [
    BuiltinEvmNetwork {
        chain_id: 8453,
        name: "Base",
        rpc_url: "basevault://base-usdc",
        enabled: true,
    },
    BuiltinEvmNetwork {
        chain_id: 42161,
        name: "Arbitrum One",
        rpc_url: "basevault://arb-usdc",
        enabled: true,
    },
    BuiltinEvmNetwork {
        chain_id: 10,
        name: "OP Mainnet",
        rpc_url: "basevault://op-usdc",
        enabled: true,
    },
    BuiltinEvmNetwork {
        chain_id: 137,
        name: "Polygon",
        rpc_url: "basevault://polygon-usdc",
        enabled: true,
    },
    BuiltinEvmNetwork {
        chain_id: 1,
        name: "Ethereum",
        rpc_url: "basevault://eth-usdc",
        enabled: true,
    },
    BuiltinEvmNetwork {
        chain_id: 43114,
        name: "Avalanche C-Chain",
        rpc_url: "basevault://avax-usdc",
        enabled: true,
    },
    BuiltinEvmNetwork {
        chain_id: 56,
        name: "BNB Smart Chain",
        rpc_url: "legacy://bsc",
        enabled: false,
    },
];

// Native Circle USDC rails are settled through BaseVault. Legacy USDT and BSC
// records remain seeded as disabled so historical ledger rows retain metadata.
const BUILTIN_ASSETS: [BuiltinAsset; 13] = [
    BuiltinAsset {
        id: "8453-USDC",
        chain_id: 8453,
        symbol: "USDC",
        contract_address: "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913",
        token_decimals: 6,
        rail: Some("base-usdc"),
        default_deposit_enabled: true,
        default_withdrawal_enabled: true,
    },
    BuiltinAsset {
        id: "42161-USDC",
        chain_id: 42161,
        symbol: "USDC",
        contract_address: "0xaf88d065e77c8cc2239327c5edb3a432268e5831",
        token_decimals: 6,
        rail: Some("arb-usdc"),
        default_deposit_enabled: true,
        default_withdrawal_enabled: true,
    },
    BuiltinAsset {
        id: "10-USDC",
        chain_id: 10,
        symbol: "USDC",
        contract_address: "0x0b2c639c533813f4aa9d7837caf62653d097ff85",
        token_decimals: 6,
        rail: Some("op-usdc"),
        default_deposit_enabled: true,
        default_withdrawal_enabled: true,
    },
    BuiltinAsset {
        id: "137-USDC",
        chain_id: 137,
        symbol: "USDC",
        contract_address: "0x3c499c542cef5e3811e1192ce70d8cc03d5c3359",
        token_decimals: 6,
        rail: Some("polygon-usdc"),
        default_deposit_enabled: true,
        default_withdrawal_enabled: true,
    },
    BuiltinAsset {
        id: "1-USDC",
        chain_id: 1,
        symbol: "USDC",
        contract_address: "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
        token_decimals: 6,
        rail: Some("eth-usdc"),
        default_deposit_enabled: false,
        default_withdrawal_enabled: true,
    },
    BuiltinAsset {
        id: "43114-USDC",
        chain_id: 43114,
        symbol: "USDC",
        contract_address: "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e",
        token_decimals: 6,
        rail: Some("avax-usdc"),
        default_deposit_enabled: false,
        default_withdrawal_enabled: true,
    },
    BuiltinAsset {
        id: "1-USDT",
        chain_id: 1,
        symbol: "USDT",
        contract_address: "0xdac17f958d2ee523a2206206994597c13d831ec7",
        token_decimals: 6,
        rail: None,
        default_deposit_enabled: false,
        default_withdrawal_enabled: false,
    },
    BuiltinAsset {
        id: "56-USDC",
        chain_id: 56,
        symbol: "USDC",
        contract_address: "0x8ac76a51cc950d9822d68b83fe1ad97b32cd580d",
        token_decimals: 18,
        rail: None,
        default_deposit_enabled: false,
        default_withdrawal_enabled: false,
    },
    BuiltinAsset {
        id: "56-USDT",
        chain_id: 56,
        symbol: "USDT",
        contract_address: "0x55d398326f99059ff775485246999027b3197955",
        token_decimals: 18,
        rail: None,
        default_deposit_enabled: false,
        default_withdrawal_enabled: false,
    },
    BuiltinAsset {
        id: "8453-USDT",
        chain_id: 8453,
        symbol: "USDT",
        contract_address: "0xfde4c96c8593536e31f229ea8f37b2ada2699bb2",
        token_decimals: 6,
        rail: None,
        default_deposit_enabled: false,
        default_withdrawal_enabled: false,
    },
    BuiltinAsset {
        id: "42161-USDT",
        chain_id: 42161,
        symbol: "USDT",
        contract_address: "0xfd086bc7cd5c481dcc9c85ebe478a1c0b69fcbb9",
        token_decimals: 6,
        rail: None,
        default_deposit_enabled: false,
        default_withdrawal_enabled: false,
    },
    BuiltinAsset {
        id: "10-USDT",
        chain_id: 10,
        symbol: "USDT",
        contract_address: "0x01bff41798a0bcf287b996046ca68b395dbc1071",
        token_decimals: 6,
        rail: None,
        default_deposit_enabled: false,
        default_withdrawal_enabled: false,
    },
    BuiltinAsset {
        id: "137-USDT",
        chain_id: 137,
        symbol: "USDT",
        contract_address: "0xc2132d05d31c914a87c6611c10748aeb04b58e8f",
        token_decimals: 6,
        rail: None,
        default_deposit_enabled: false,
        default_withdrawal_enabled: false,
    },
];

#[derive(Clone)]
struct AppState {
    db: SqlitePool,
    verifier: AuthMiniVerifier,
    write_lock: Arc<Mutex<()>>,
    withdrawal_lock: Arc<Mutex<()>>,
    reserve_cache: Arc<Mutex<basevault::ReserveCache>>,
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "authentication is required")
    }

    fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, "root access is required")
    }

    fn not_configured() -> Self {
        Self::new(StatusCode::CONFLICT, "Midas root setup is required")
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

#[derive(Serialize)]
struct Health {
    ok: bool,
    service: &'static str,
    custody_execution: &'static str,
}

#[derive(Serialize)]
struct Version {
    git_sha: &'static str,
    package_version: &'static str,
    custody_execution: &'static str,
}

#[derive(Serialize)]
struct AuthConfig {
    auth_mini_base_url: &'static str,
    audiences: Vec<&'static str>,
    linkit_base_url: &'static str,
}

#[derive(Serialize)]
struct SetupStatus {
    initialized: bool,
    root_user_id: Option<String>,
}

#[derive(Deserialize)]
struct SetupRequest {
    root_user_id: String,
}

#[derive(Serialize)]
struct Balance {
    currency: &'static str,
    available_usd_nanos: i64,
    available_usd: String,
}

#[derive(Serialize)]
struct LedgerEntry {
    id: String,
    kind: String,
    status: String,
    amount_usd_nanos: i64,
    balance_delta_usd_nanos: i64,
    pre_balance_usd_nanos: Option<i64>,
    post_balance_usd_nanos: Option<i64>,
    created_at: String,
    posted_at: Option<String>,
    asset_symbol: Option<String>,
    chain_id: Option<i64>,
    network_name: Option<String>,
    transaction_hash: Option<String>,
    external_reference: Option<String>,
    note: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct SupportedAsset {
    id: String,
    chain_id: i64,
    symbol: String,
    contract_address: String,
    token_decimals: u8,
    enabled: bool,
    deposit_enabled: bool,
    withdrawal_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network_name: Option<String>,
}

#[derive(Serialize)]
struct BaseVaultConfigView {
    base_url: Option<String>,
    api_key_configured: bool,
}

#[derive(Deserialize)]
struct BaseVaultConfigInput {
    base_url: Option<String>,
    api_key: Option<String>,
}

#[derive(Serialize)]
struct AdminBaseVaultReserveView {
    configured: bool,
    base_url: Option<String>,
    midas_total_liabilities_usd_nanos: i64,
    midas_total_liabilities_usd: String,
    reserve: Option<basevault::ReserveResponse>,
    relayer: Option<basevault::RelayerStatusResponse>,
    error: Option<String>,
}

#[derive(Serialize)]
struct WalletAddress {
    address: String,
    created_at: String,
}

#[derive(Serialize)]
struct DepositRailSyncView {
    rail: String,
    chain_id: i64,
    network_name: String,
    cumulative_usdc_raw: i64,
    credited_delta_usd_nanos: i64,
    unswept_usdc_raw: i64,
    error: Option<String>,
}

#[derive(Serialize)]
struct DepositSyncResponse {
    deposit_address: String,
    credited_usd_nanos: i64,
    credited_usd: String,
    total_cumulative_usdc_raw: i64,
    total_unswept_usdc_raw: i64,
    rails: Vec<DepositRailSyncView>,
}

#[derive(Deserialize)]
struct WithdrawalAvailabilityQuery {
    asset_id: String,
    amount_usd_nanos: Option<i64>,
}

#[derive(Serialize)]
struct AdminWithdrawal {
    id: String,
    user_id: String,
    destination_address: String,
    asset_symbol: String,
    chain_id: i64,
    network_name: String,
    amount_usd_nanos: i64,
    amount_usd: String,
    transaction_hash: Option<String>,
    status: String,
    basevault_rail: Option<String>,
    basevault_status: Option<String>,
    cctp_dest_tx_hash: Option<String>,
    cctp_forward_state: Option<String>,
    cctp_estimated_fee_usdc_raw: Option<i64>,
    cctp_estimated_receive_usdc_raw: Option<i64>,
    last_error: Option<String>,
    created_at: String,
    retryable: bool,
}

#[derive(Serialize)]
struct WithdrawalResponse {
    id: String,
    asset_symbol: String,
    destination_address: String,
    address_book_entry_id: Option<String>,
    destination_label: Option<String>,
    amount_usd_nanos: i64,
    amount_usd: String,
    transaction_hash: Option<String>,
    status: String,
    basevault_rail: Option<String>,
    basevault_status: Option<String>,
    cctp_dest_tx_hash: Option<String>,
    cctp_forward_state: Option<String>,
    cctp_estimated_fee_usdc_raw: Option<i64>,
    cctp_estimated_receive_usdc_raw: Option<i64>,
}

#[derive(Serialize)]
struct AdminBalanceSummary {
    user_count: i64,
    funded_user_count: i64,
    total_available_usd_nanos: i64,
    total_available_usd: String,
}

#[derive(Serialize)]
struct AdminUserBalance {
    user_id: String,
    created_at: String,
    available_usd_nanos: i64,
    available_usd: String,
}

#[derive(Serialize)]
struct AdminBalancesResponse {
    summary: AdminBalanceSummary,
    users: Vec<AdminUserBalance>,
}

#[derive(Serialize)]
struct FundUser {
    id: String,
    name: String,
    api_key_prefix: String,
    available_usd_nanos: i64,
    available_usd: String,
    created_at: String,
}

#[derive(Deserialize)]
struct FundUserInput {
    name: String,
}

#[derive(Serialize)]
struct FundUserApiKey {
    user: FundUser,
    api_key: String,
}

#[derive(Deserialize)]
struct AdminAdjustmentInput {
    user_id: String,
    amount_usd_nanos: i64,
    note: Option<String>,
}

#[derive(Deserialize, Default)]
struct AdminLedgerQuery {
    kind: Option<String>,
    status: Option<String>,
    user_id: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

struct AdminLedgerFilters {
    kind: Option<String>,
    status: Option<String>,
    user_id: Option<String>,
    limit: i64,
    offset: i64,
}

#[derive(Serialize, Debug)]
struct AdminLedgerEntry {
    id: String,
    user_id: String,
    counterparty_user_id: Option<String>,
    operator_user_id: Option<String>,
    kind: String,
    status: String,
    amount_usd_nanos: i64,
    balance_delta_usd_nanos: i64,
    pre_balance_usd_nanos: Option<i64>,
    post_balance_usd_nanos: Option<i64>,
    created_at: String,
    posted_at: Option<String>,
    asset_symbol: Option<String>,
    chain_id: Option<i64>,
    network_name: Option<String>,
    transaction_hash: Option<String>,
    external_reference: Option<String>,
    note: Option<String>,
}

#[derive(Serialize)]
struct AdminLedgerPage {
    entries: Vec<AdminLedgerEntry>,
    total: i64,
    limit: i64,
    offset: i64,
}

#[derive(Deserialize)]
struct TransferRequest {
    recipient_user_id: String,
    amount_usd_nanos: i64,
    note: Option<String>,
}

#[derive(Serialize)]
struct TransferResponse {
    id: String,
    amount_usd_nanos: i64,
    amount_usd: String,
    recipient_user_id: String,
    status: &'static str,
}

#[derive(Deserialize)]
struct WithdrawalRequest {
    asset_id: String,
    destination_address: String,
    amount_usd_nanos: i64,
    note: Option<String>,
}

#[derive(Serialize)]
struct AddressBookEntry {
    id: String,
    chain_id: i64,
    chain_name: String,
    label: String,
    address: String,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize)]
struct AddressBookEntryInput {
    chain_id: i64,
    label: String,
    address: String,
}

#[derive(Deserialize)]
struct AddressBookEntryUpdate {
    label: String,
}

#[derive(Deserialize)]
struct WithdrawalAddressBookInput {
    label: String,
}

#[derive(Serialize)]
struct WithdrawalAddressTarget {
    note_id: Option<String>,
    asset_id: String,
    asset_symbol: String,
    chain_id: i64,
    network_name: String,
    address: String,
    label: Option<String>,
    last_withdrawn_at: String,
}

#[derive(Deserialize)]
struct WithdrawalTargetNoteInput {
    asset_id: String,
    address: String,
    label: String,
}

#[derive(Serialize)]
struct PaymentAgreement {
    id: String,
    owner_user_id: String,
    name: String,
    api_key_prefix: String,
    created_at: String,
    updated_at: String,
}

#[derive(Serialize)]
struct PaymentAgreementApiKey {
    agreement: PaymentAgreement,
    api_key: String,
}

#[derive(Serialize)]
struct PaymentAgreementDetail {
    agreement: PaymentAgreement,
    bound: bool,
}

#[derive(Deserialize)]
struct PaymentAgreementInput {
    name: String,
}

#[derive(Serialize)]
struct PaymentAgreementBinding {
    agreement: PaymentAgreement,
    created_at: String,
}

#[derive(Deserialize)]
struct PaymentAgreementChargeInput {
    user_id: String,
    amount_usd_nanos: i64,
    reference: Option<String>,
}

#[derive(Deserialize)]
struct PaymentAgreementPayoutInput {
    user_id: String,
    amount_usd_nanos: i64,
    reference: Option<String>,
}

#[derive(Deserialize)]
struct PaymentAgreementChargeSummaryInput {
    user_ids: Vec<String>,
}

#[derive(Serialize, Debug)]
struct PaymentAgreementCharge {
    id: String,
    agreement_id: String,
    payer_user_id: String,
    owner_user_id: String,
    amount_usd_nanos: i64,
    amount_usd: String,
    created_at: String,
}

#[derive(Deserialize)]
struct PaymentAgreementChargeBatchInput {
    items: Vec<PaymentAgreementChargeInput>,
}

#[derive(Serialize, Debug)]
struct PaymentAgreementChargeBatch {
    id: String,
    agreement_id: String,
    created_at: String,
    charges: Vec<PaymentAgreementCharge>,
}

#[derive(Serialize, Debug)]
struct PaymentAgreementPayout {
    id: String,
    agreement_id: String,
    recipient_user_id: String,
    owner_user_id: String,
    amount_usd_nanos: i64,
    amount_usd: String,
    reference: Option<String>,
    created_at: String,
}

#[derive(Serialize)]
struct PaymentAgreementChargeSummary {
    agreement_id: String,
    payers: Vec<PaymentAgreementPayerSummary>,
}

#[derive(Serialize)]
struct PaymentAgreementPayerSummary {
    user_id: String,
    bound: bool,
    total_paid_usd_nanos: i64,
    total_paid_usd: String,
    charge_count: i64,
    last_charged_at: Option<String>,
}

#[derive(Deserialize)]
struct InboundTransferSummaryRequest {
    sender_user_ids: Vec<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
struct InboundTransferSenderSummary {
    sender_user_id: String,
    recipient_user_id: String,
    total_received_usd_nanos: i64,
    total_received_usd: String,
    transfer_count: i64,
    last_received_at: Option<String>,
}

#[derive(Serialize)]
struct InboundTransferSummaryResponse {
    recipient_user_id: String,
    senders: Vec<InboundTransferSenderSummary>,
}

struct LedgerInsert<'a> {
    id: &'a str,
    user_id: &'a str,
    kind: &'a str,
    status: &'a str,
    asset_id: Option<&'a str>,
    amount_usd_nanos: i64,
    balance_delta_usd_nanos: i64,
    counterparty_user_id: Option<&'a str>,
    external_reference: Option<&'a str>,
    note: Option<&'a str>,
    now: &'a str,
}

struct OperationInsert<'a> {
    id: &'a str,
    user_id: &'a str,
    kind: &'a str,
    idempotency_key: &'a str,
    resource_id: &'a str,
    status: &'a str,
    now: &'a str,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let data_dir = data_dir();
    std::fs::create_dir_all(&data_dir)?;
    let db_path = data_dir.join("midas.sqlite3");
    let db = open_db(&db_path).await?;
    migrate(&db).await?;
    let verifier = AuthMiniVerifier::from_issuer(
        AUTH_MINI_BASE_URL,
        AUTH_MINI_AUDIENCE.to_string(),
        JwksCachePolicy::default(),
    )
    .await
    .context("initialize Auth Mini verifier")?;
    let state = AppState {
        db,
        verifier,
        write_lock: Arc::new(Mutex::new(())),
        withdrawal_lock: Arc::new(Mutex::new(())),
        reserve_cache: Arc::new(Mutex::new(basevault::ReserveCache::default())),
    };
    start_withdrawal_refresher(state.clone());
    start_deposit_syncer(state.clone());
    let app = app(state);
    let addr = "127.0.0.1:8787"
        .parse::<SocketAddr>()
        .context("parse Midas listener address")?;
    println!("Midas listening on http://{addr}");
    axum::serve(tokio::net::TcpListener::bind(addr).await?, app).await?;
    Ok(())
}

fn app(state: AppState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/version", get(version))
        .route("/openapi.yaml", get(openapi_yaml))
        .route("/auth/config", get(auth_config))
        .route("/setup/status", get(setup_status))
        .route("/setup/initialize", post(setup_initialize))
        .route("/assets", get(list_assets))
        .route("/balances/me", get(my_balance))
        .route("/ledger/me", get(my_ledger))
        .route(
            "/internal-transfers/me/inbound/:sender_user_id",
            get(my_inbound_transfer_summary),
        )
        .route(
            "/internal-transfers/me/inbound/summary",
            post(my_inbound_transfer_summaries),
        )
        .route("/wallet-addresses/me", get(my_wallet_addresses))
        .route("/deposits/sync", post(sync_my_deposits))
        .route("/transfers", post(create_transfer))
        .route(
            "/address-book/me",
            get(my_address_book).post(create_address_book_entry),
        )
        .route(
            "/address-book/me/:id",
            put(update_address_book_entry).delete(delete_address_book_entry),
        )
        .route(
            "/withdrawal-targets/me",
            get(my_withdrawal_targets).put(save_withdrawal_target_note),
        )
        .route(
            "/withdrawal-targets/me/:id",
            axum::routing::delete(delete_withdrawal_target_note),
        )
        .route(
            "/withdrawal-availability",
            get(read_withdrawal_availability),
        )
        .route("/withdrawals", get(my_withdrawals).post(create_withdrawal))
        .route(
            "/withdrawals/:id/address-book",
            post(save_withdrawal_destination),
        )
        .route("/withdrawals/:id/finalize", post(finalize_withdrawal))
        .route(
            "/agreements/owned",
            get(my_owned_agreements).post(create_payment_agreement),
        )
        .route(
            "/agreements/bindings/me",
            get(my_payment_agreement_bindings),
        )
        .route("/agreements/:id", get(payment_agreement_detail))
        .route(
            "/agreements/:id/bind",
            post(bind_payment_agreement).delete(unbind_payment_agreement),
        )
        .route(
            "/agreements/:id/api-key",
            post(rotate_payment_agreement_api_key),
        )
        .route(
            "/agreements/:id/charges/summary",
            post(payment_agreement_charge_summary),
        )
        .route("/agreements/:id/charges", post(charge_payment_agreement))
        .route(
            "/agreements/:id/charge-batches",
            post(charge_payment_agreement_batch),
        )
        .route("/agreements/:id/payouts", post(payout_payment_agreement))
        .route(
            "/admin/basevault/config",
            get(read_basevault_config).put(write_basevault_config),
        )
        .route("/admin/basevault/reserve", get(read_basevault_reserve))
        .route("/admin/basevault/tick", post(trigger_basevault_tick))
        .route(
            "/admin/basevault/rebalance",
            post(trigger_basevault_rebalance),
        )
        .route(
            "/admin/fund-users",
            get(list_fund_users).post(create_fund_user),
        )
        .route(
            "/admin/fund-users/:id/api-key",
            post(rotate_fund_user_api_key),
        )
        .route("/admin/fund-users/:id/ledger", get(fund_user_ledger))
        .route(
            "/admin/fund-users/:id/withdrawals",
            post(create_fund_user_withdrawal),
        )
        .route("/admin/adjustments", post(create_admin_adjustment))
        .route("/admin/balances", get(list_admin_balances))
        .route("/admin/ledger", get(list_admin_ledger))
        .route("/admin/withdrawals", get(list_admin_withdrawals))
        .route("/admin/withdrawals/:id/retry", post(retry_withdrawal))
        .with_state(state);
    Router::new()
        .nest("/api", api)
        .fallback_service(ServeDir::new("web/dist"))
        .layer(
            CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_headers([
                    header::AUTHORIZATION,
                    header::CONTENT_TYPE,
                    header::HeaderName::from_static("idempotency-key"),
                    header::HeaderName::from_static("x-api-key"),
                ])
                .allow_methods(tower_http::cors::Any),
        )
}

async fn health() -> Json<Health> {
    Json(Health {
        ok: true,
        service: "midas",
        custody_execution: "basevault",
    })
}

async fn version() -> Json<Version> {
    Json(Version {
        git_sha: option_env!("MIDAS_BUILD_SHA").unwrap_or("development"),
        package_version: env!("CARGO_PKG_VERSION"),
        custody_execution: "basevault",
    })
}

async fn openapi_yaml() -> ([(axum::http::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "application/yaml; charset=utf-8")],
        include_str!("../openapi.yaml"),
    )
}

async fn auth_config() -> Json<AuthConfig> {
    Json(AuthConfig {
        auth_mini_base_url: AUTH_MINI_BASE_URL,
        audiences: vec![AUTH_MINI_AUDIENCE, "linkit.ntnl.io"],
        linkit_base_url: "https://linkit.ntnl.io",
    })
}

async fn setup_status(State(state): State<AppState>) -> Result<Json<SetupStatus>, ApiError> {
    let root_user_id = meta(&state.db, ROOT_USER_ID_KEY).await.map_err(db_error)?;
    Ok(Json(SetupStatus {
        initialized: root_user_id.is_some(),
        root_user_id,
    }))
}

async fn setup_initialize(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<SetupRequest>,
) -> Result<Json<SetupStatus>, ApiError> {
    let caller = require_user(&state, &headers).await?;
    if caller != input.root_user_id {
        return Err(ApiError::forbidden());
    }
    let _write = state.write_lock.lock().await;
    if meta(&state.db, ROOT_USER_ID_KEY)
        .await
        .map_err(db_error)?
        .is_some()
    {
        return Err(ApiError::not_configured());
    }
    set_meta(&state.db, ROOT_USER_ID_KEY, &caller)
        .await
        .map_err(db_error)?;
    Ok(Json(SetupStatus {
        initialized: true,
        root_user_id: Some(caller),
    }))
}

async fn list_assets(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<SupportedAsset>>, ApiError> {
    require_internal_user(&state, &headers).await?;
    let live_rails = match load_basevault_client(&state.db).await {
        Ok(client) => client.rails().await.ok(),
        Err(_) => None,
    };
    Ok(Json(builtin_assets_with_rails(live_rails.as_ref())))
}

async fn my_balance(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Balance>, ApiError> {
    let user_id = require_internal_user(&state, &headers).await?;
    let nanos = available_balance(&state.db, &user_id).await?;
    Ok(Json(Balance {
        currency: "USD",
        available_usd_nanos: nanos,
        available_usd: format_usd(nanos),
    }))
}

async fn my_ledger(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<LedgerEntry>>, ApiError> {
    let user_id = require_internal_user(&state, &headers).await?;
    Ok(Json(load_user_ledger(&state.db, &user_id).await?))
}

async fn my_inbound_transfer_summary(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(sender_user_id): Path<String>,
) -> Result<Json<InboundTransferSenderSummary>, ApiError> {
    let recipient_user_id = require_fund_user_api_key(&state, fund_user_api_key(&headers)?).await?;
    valid_sender_user_id(&sender_user_id)?;
    Ok(Json(
        load_inbound_transfer_summaries(&state.db, &recipient_user_id, &[sender_user_id])
            .await?
            .pop()
            .expect("one requested sender always produces one summary"),
    ))
}

async fn my_inbound_transfer_summaries(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<InboundTransferSummaryRequest>,
) -> Result<Json<InboundTransferSummaryResponse>, ApiError> {
    let recipient_user_id = require_fund_user_api_key(&state, fund_user_api_key(&headers)?).await?;
    valid_sender_user_ids(&input.sender_user_ids)?;
    let senders =
        load_inbound_transfer_summaries(&state.db, &recipient_user_id, &input.sender_user_ids)
            .await?;
    Ok(Json(InboundTransferSummaryResponse {
        recipient_user_id,
        senders,
    }))
}

fn valid_sender_user_id(value: &str) -> Result<(), ApiError> {
    Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| ApiError::invalid("sender_user_id must be a Midas UUID"))
}

fn valid_sender_user_ids(values: &[String]) -> Result<(), ApiError> {
    if values.is_empty() || values.len() > 100 {
        return Err(ApiError::invalid(
            "sender_user_ids must contain between 1 and 100 Midas UUIDs",
        ));
    }
    let mut unique = HashSet::new();
    for value in values {
        valid_sender_user_id(value)?;
        if !unique.insert(value) {
            return Err(ApiError::invalid(
                "sender_user_ids must not contain duplicates",
            ));
        }
    }
    Ok(())
}

async fn load_inbound_transfer_summaries(
    db: &SqlitePool,
    recipient_user_id: &str,
    sender_user_ids: &[String],
) -> Result<Vec<InboundTransferSenderSummary>, ApiError> {
    let mut query = sqlx::QueryBuilder::<Sqlite>::new(
        "SELECT sender_user_id,COALESCE(SUM(amount_usd_nanos),0),COUNT(*),MAX(created_at) FROM internal_transfers WHERE recipient_user_id=",
    );
    query.push_bind(recipient_user_id);
    query.push(" AND sender_user_id IN (");
    {
        let mut separated = query.separated(",");
        for sender_user_id in sender_user_ids {
            separated.push_bind(sender_user_id);
        }
    }
    query.push(") GROUP BY sender_user_id");
    let totals = query
        .build()
        .fetch_all(db)
        .await
        .map_err(db_error)?
        .into_iter()
        .map(|row| {
            (
                row.get::<String, _>(0),
                (
                    row.get::<i64, _>(1),
                    row.get::<i64, _>(2),
                    row.get::<Option<String>, _>(3),
                ),
            )
        })
        .collect::<HashMap<_, _>>();
    Ok(sender_user_ids
        .iter()
        .map(|sender_user_id| {
            let (total_received_usd_nanos, transfer_count, last_received_at) =
                totals.get(sender_user_id).cloned().unwrap_or((0, 0, None));
            InboundTransferSenderSummary {
                sender_user_id: sender_user_id.clone(),
                recipient_user_id: recipient_user_id.to_owned(),
                total_received_usd_nanos,
                total_received_usd: format_usd(total_received_usd_nanos),
                transfer_count,
                last_received_at,
            }
        })
        .collect())
}

async fn load_user_ledger(db: &SqlitePool, user_id: &str) -> Result<Vec<LedgerEntry>, ApiError> {
    let rows = sqlx::query(
        "SELECT e.id,e.kind,e.status,e.amount_usd_nanos,e.balance_delta_usd_nanos,e.created_at,e.posted_at,e.external_reference,e.note,a.symbol,a.chain_id,n.name,CASE WHEN w.basevault_rail IS NOT NULL AND w.basevault_rail != 'base-usdc' THEN w.cctp_dest_tx_hash ELSE COALESCE(d.transaction_hash,w.transaction_hash) END,e.pre_balance_usd_nanos,e.post_balance_usd_nanos FROM ledger_entries e LEFT JOIN supported_assets a ON a.id=e.asset_id LEFT JOIN evm_networks n ON n.chain_id=a.chain_id LEFT JOIN deposits d ON d.ledger_entry_id=e.id LEFT JOIN withdrawals w ON w.ledger_entry_id=e.id WHERE e.user_id=?1 ORDER BY e.created_at DESC,e.id DESC LIMIT 100",
    )
    .bind(user_id)
    .fetch_all(db)
    .await
    .map_err(db_error)?;
    Ok(rows.into_iter().map(ledger_entry).collect())
}

fn ledger_entry(row: sqlx::sqlite::SqliteRow) -> LedgerEntry {
    LedgerEntry {
        id: row.get(0),
        kind: row.get(1),
        status: row.get(2),
        amount_usd_nanos: row.get(3),
        balance_delta_usd_nanos: row.get(4),
        created_at: row.get(5),
        posted_at: row.get(6),
        external_reference: row.get(7),
        note: row.get(8),
        asset_symbol: row.get(9),
        chain_id: row.get(10),
        network_name: row.get(11),
        transaction_hash: row.get(12),
        pre_balance_usd_nanos: row.get(13),
        post_balance_usd_nanos: row.get(14),
    }
}

async fn my_wallet_addresses(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<WalletAddress>>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let client = match load_basevault_client(&state.db).await {
        Ok(client) => client,
        Err(basevault::BaseVaultError::NotConfigured) => return Ok(Json(Vec::new())),
        Err(err) => return Err(basevault_error(err)),
    };
    let view = client
        .get_deposit_slot(&user_id)
        .await
        .map_err(basevault_error)?;
    let wallet = upsert_basevault_deposit_wallet(
        &state.db,
        &state.write_lock,
        &user_id,
        &view.slot_id,
        &view.deposit_address,
    )
    .await?;
    Ok(Json(vec![wallet]))
}

async fn upsert_basevault_deposit_wallet(
    db: &SqlitePool,
    write_lock: &Mutex<()>,
    user_id: &str,
    slot_id: &str,
    deposit_address: &str,
) -> Result<WalletAddress, ApiError> {
    let normalized = parse_evm_address(deposit_address, "deposit_address")?;
    let now = Utc::now().to_rfc3339();
    let _write = write_lock.lock().await;
    sqlx::query(
        "INSERT INTO basevault_deposit_wallets(user_id,slot_id,deposit_address,created_at,updated_at) VALUES(?1,?2,?3,?4,?4) ON CONFLICT(user_id) DO UPDATE SET slot_id=excluded.slot_id,deposit_address=excluded.deposit_address,updated_at=excluded.updated_at",
    )
    .bind(user_id)
    .bind(slot_id)
    .bind(&normalized)
    .bind(&now)
    .execute(db)
    .await
    .map_err(db_error)?;
    let created_at: String =
        sqlx::query_scalar("SELECT created_at FROM basevault_deposit_wallets WHERE user_id=?1")
            .bind(user_id)
            .fetch_one(db)
            .await
            .map_err(db_error)?;
    Ok(WalletAddress {
        address: normalized,
        created_at,
    })
}

async fn sync_my_deposits(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<DepositSyncResponse>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let client = load_basevault_client(&state.db)
        .await
        .map_err(basevault_error)?;
    let response = sync_user_deposits_with_basevault(&state, &client, &user_id).await?;
    Ok(Json(response))
}

async fn sync_user_deposits_with_basevault(
    state: &AppState,
    client: &basevault::BaseVaultClient,
    user_id: &str,
) -> Result<DepositSyncResponse, ApiError> {
    let sync = client
        .sync_deposit_slot(user_id)
        .await
        .map_err(basevault_error)?;
    let response =
        credit_basevault_deposit_sync(&state.db, &state.write_lock, user_id, &sync).await?;
    if response.credited_usd_nanos > 0 {
        state.reserve_cache.lock().await.invalidate();
    }
    Ok(response)
}

async fn credit_basevault_deposit_sync(
    db: &SqlitePool,
    write_lock: &Mutex<()>,
    user_id: &str,
    sync: &basevault::DepositSlotSyncResult,
) -> Result<DepositSyncResponse, ApiError> {
    let normalized_address = parse_evm_address(&sync.deposit_address, "deposit_address")?;
    let now = Utc::now().to_rfc3339();
    let _write = write_lock.lock().await;
    let mut tx = db.begin().await.map_err(db_error)?;
    sqlx::query(
        "INSERT INTO basevault_deposit_wallets(user_id,slot_id,deposit_address,created_at,updated_at) VALUES(?1,?2,?3,?4,?4) ON CONFLICT(user_id) DO UPDATE SET slot_id=excluded.slot_id,deposit_address=excluded.deposit_address,updated_at=excluded.updated_at",
    )
    .bind(user_id)
    .bind(&sync.slot_id)
    .bind(&normalized_address)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;

    let mut total_credited_nanos: i64 = 0;
    let mut rail_views = Vec::with_capacity(sync.rails.len());
    for rail in &sync.rails {
        let mut credited_delta_nanos: i64 = 0;
        if rail.error.is_none()
            && let Some(asset_id) = basevault::rail_to_asset_id(&rail.rail)
        {
            let previous_credited: i64 = sqlx::query_scalar(
                "SELECT credited_cumulative_usdc_raw FROM basevault_deposit_slots WHERE user_id=?1 AND rail=?2",
            )
            .bind(user_id)
            .bind(&rail.rail)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .unwrap_or(0);
            let new_cumulative = rail.cumulative_usdc_raw.max(previous_credited);
            let delta_raw = new_cumulative - previous_credited;
            if delta_raw > 0 {
                let delta_nanos =
                    basevault::usdc_raw_to_usd_nanos(delta_raw).map_err(ApiError::invalid)?;
                let ledger_id = Uuid::new_v4().to_string();
                let reference = format!("basevault:{user_id}:{}:{new_cumulative}", rail.rail);
                let note = format!("BaseVault USDC deposit ({})", rail.name);
                insert_ledger(
                    &mut tx,
                    LedgerInsert {
                        id: &ledger_id,
                        user_id,
                        kind: "deposit",
                        status: "posted",
                        asset_id: Some(asset_id),
                        amount_usd_nanos: delta_nanos,
                        balance_delta_usd_nanos: delta_nanos,
                        counterparty_user_id: None,
                        external_reference: Some(&reference),
                        note: Some(&note),
                        now: &now,
                    },
                )
                .await?;
                total_credited_nanos = total_credited_nanos
                    .checked_add(delta_nanos)
                    .ok_or_else(|| ApiError::invalid("deposit credit overflows USD balance"))?;
                credited_delta_nanos = delta_nanos;
            }
            sqlx::query(
                "INSERT INTO basevault_deposit_slots(user_id,rail,slot_id,deposit_address,credited_cumulative_usdc_raw,swept_usdc_raw,unswept_usdc_raw,last_synced_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(user_id,rail) DO UPDATE SET slot_id=excluded.slot_id,deposit_address=excluded.deposit_address,credited_cumulative_usdc_raw=MAX(basevault_deposit_slots.credited_cumulative_usdc_raw,excluded.credited_cumulative_usdc_raw),swept_usdc_raw=excluded.swept_usdc_raw,unswept_usdc_raw=excluded.unswept_usdc_raw,last_synced_at=excluded.last_synced_at",
            )
            .bind(user_id)
            .bind(&rail.rail)
            .bind(&sync.slot_id)
            .bind(&normalized_address)
            .bind(new_cumulative)
            .bind(rail.swept_usdc_raw.max(0))
            .bind(rail.unswept_usdc_raw.max(0))
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        }
        rail_views.push(DepositRailSyncView {
            rail: rail.rail.clone(),
            chain_id: rail.chain_id,
            network_name: rail.name.clone(),
            cumulative_usdc_raw: rail.cumulative_usdc_raw,
            credited_delta_usd_nanos: credited_delta_nanos,
            unswept_usdc_raw: rail.unswept_usdc_raw,
            error: rail.error.clone(),
        });
    }
    tx.commit().await.map_err(db_error)?;
    Ok(DepositSyncResponse {
        deposit_address: normalized_address,
        credited_usd_nanos: total_credited_nanos,
        credited_usd: format_usd(total_credited_nanos),
        total_cumulative_usdc_raw: sync.total_cumulative_usdc_raw,
        total_unswept_usdc_raw: sync.total_unswept_usdc_raw,
        rails: rail_views,
    })
}

async fn create_transfer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<TransferRequest>,
) -> Result<Json<TransferResponse>, ApiError> {
    let sender = require_internal_user(&state, &headers).await?;
    let idempotency_key = idempotency_key(&headers)?;
    if input.amount_usd_nanos <= 0 {
        return Err(ApiError::invalid(
            "transfer amount must be greater than zero",
        ));
    }
    if input.recipient_user_id == sender {
        return Err(ApiError::invalid(
            "a transfer recipient must be another user",
        ));
    }
    Uuid::parse_str(&input.recipient_user_id)
        .map_err(|_| ApiError::invalid("recipient_user_id must be a Midas UUID"))?;
    let _write = state.write_lock.lock().await;
    Ok(Json(
        post_transfer(&state.db, &sender, &input, &idempotency_key).await?,
    ))
}

async fn post_transfer(
    db: &SqlitePool,
    sender: &str,
    input: &TransferRequest,
    idempotency_key: &str,
) -> Result<TransferResponse, ApiError> {
    if let Some(existing) = operation_resource(db, sender, "transfer", idempotency_key).await? {
        return read_transfer_response(db, &existing).await;
    }
    if available_balance(db, sender).await? < input.amount_usd_nanos {
        return Err(ApiError::conflict(
            "the available USD balance is insufficient",
        ));
    }
    let transfer_id = Uuid::new_v4().to_string();
    let sender_ledger_id = Uuid::new_v4().to_string();
    let recipient_ledger_id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin().await.map_err(db_error)?;
    sqlx::query("INSERT OR IGNORE INTO users(id) VALUES(?1)")
        .bind(&input.recipient_user_id)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    let outgoing_reference = format!("transfer:{transfer_id}:out");
    insert_ledger(
        &mut tx,
        LedgerInsert {
            id: &sender_ledger_id,
            user_id: sender,
            kind: "transfer_out",
            status: "posted",
            asset_id: None,
            amount_usd_nanos: input.amount_usd_nanos,
            balance_delta_usd_nanos: -input.amount_usd_nanos,
            counterparty_user_id: Some(&input.recipient_user_id),
            external_reference: Some(&outgoing_reference),
            note: input.note.as_deref(),
            now: &now,
        },
    )
    .await?;
    let incoming_reference = format!("transfer:{transfer_id}:in");
    insert_ledger(
        &mut tx,
        LedgerInsert {
            id: &recipient_ledger_id,
            user_id: &input.recipient_user_id,
            kind: "transfer_in",
            status: "posted",
            asset_id: None,
            amount_usd_nanos: input.amount_usd_nanos,
            balance_delta_usd_nanos: input.amount_usd_nanos,
            counterparty_user_id: Some(sender),
            external_reference: Some(&incoming_reference),
            note: input.note.as_deref(),
            now: &now,
        },
    )
    .await?;
    sqlx::query("INSERT INTO internal_transfers(id,sender_user_id,recipient_user_id,amount_usd_nanos,sender_ledger_entry_id,recipient_ledger_entry_id,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)")
        .bind(&transfer_id)
        .bind(sender)
        .bind(&input.recipient_user_id)
        .bind(input.amount_usd_nanos)
        .bind(&sender_ledger_id)
        .bind(&recipient_ledger_id)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    let operation_id = Uuid::new_v4().to_string();
    insert_operation(
        &mut tx,
        OperationInsert {
            id: &operation_id,
            user_id: sender,
            kind: "transfer",
            idempotency_key,
            resource_id: &transfer_id,
            status: "completed",
            now: &now,
        },
    )
    .await?;
    tx.commit().await.map_err(db_error)?;
    read_transfer_response(db, &transfer_id).await
}

async fn my_withdrawal_targets(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<WithdrawalAddressTarget>>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    Ok(Json(load_withdrawal_targets(&state.db, &user_id).await?))
}

async fn load_withdrawal_targets(
    db: &SqlitePool,
    user_id: &str,
) -> Result<Vec<WithdrawalAddressTarget>, ApiError> {
    let rows = sqlx::query("SELECT n.id,a.id,a.symbol,a.chain_id,e.name,w.destination_address,n.label,MAX(w.created_at) FROM withdrawals w JOIN supported_assets a ON a.id=w.asset_id JOIN evm_networks e ON e.chain_id=a.chain_id LEFT JOIN withdrawal_target_notes n ON n.user_id=w.user_id AND n.asset_id=w.asset_id AND n.address=w.destination_address WHERE w.user_id=?1 AND w.transaction_hash IS NOT NULL GROUP BY n.id,a.id,a.symbol,a.chain_id,e.name,w.destination_address,n.label ORDER BY MAX(w.created_at) DESC,w.destination_address,a.id")
        .bind(user_id)
        .fetch_all(db)
        .await
        .map_err(db_error)?;
    Ok(rows.into_iter().map(withdrawal_address_target).collect())
}

async fn save_withdrawal_target_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<WithdrawalTargetNoteInput>,
) -> Result<Json<WithdrawalAddressTarget>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    builtin_asset(&input.asset_id)
        .ok_or_else(|| ApiError::invalid("the withdrawal asset is not supported"))?;
    let address = parse_evm_address(&input.address, "address")?;
    let label = address_book_label(&input.label)?;
    let used: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM withdrawals WHERE user_id=?1 AND asset_id=?2 AND destination_address=?3 AND transaction_hash IS NOT NULL)")
        .bind(&user_id)
        .bind(&input.asset_id)
        .bind(&address)
        .fetch_one(&state.db)
        .await
        .map_err(db_error)?;
    if !used {
        return Err(ApiError::invalid(
            "only a previously broadcast withdrawal destination can be saved",
        ));
    }
    let now = Utc::now().to_rfc3339();
    let _write = state.write_lock.lock().await;
    sqlx::query("INSERT INTO withdrawal_target_notes(id,user_id,asset_id,address,label,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?6) ON CONFLICT(user_id,asset_id,address) DO UPDATE SET label=excluded.label,updated_at=excluded.updated_at")
        .bind(Uuid::new_v4().to_string())
        .bind(&user_id)
        .bind(&input.asset_id)
        .bind(&address)
        .bind(&label)
        .bind(now)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    Ok(Json(
        read_withdrawal_target(&state.db, &user_id, &input.asset_id, &address).await?,
    ))
}

async fn read_withdrawal_target(
    db: &SqlitePool,
    user_id: &str,
    asset_id: &str,
    address: &str,
) -> Result<WithdrawalAddressTarget, ApiError> {
    let row = sqlx::query("SELECT n.id,a.id,a.symbol,a.chain_id,e.name,w.destination_address,n.label,MAX(w.created_at) FROM withdrawals w JOIN supported_assets a ON a.id=w.asset_id JOIN evm_networks e ON e.chain_id=a.chain_id LEFT JOIN withdrawal_target_notes n ON n.user_id=w.user_id AND n.asset_id=w.asset_id AND n.address=w.destination_address WHERE w.user_id=?1 AND a.id=?2 AND w.destination_address=?3 AND w.transaction_hash IS NOT NULL GROUP BY n.id,a.id,a.symbol,a.chain_id,e.name,w.destination_address,n.label")
        .bind(user_id)
        .bind(asset_id)
        .bind(address)
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| ApiError::invalid("withdrawal target does not exist"))?;
    Ok(withdrawal_address_target(row))
}

fn withdrawal_address_target(row: sqlx::sqlite::SqliteRow) -> WithdrawalAddressTarget {
    WithdrawalAddressTarget {
        note_id: row.get(0),
        asset_id: row.get(1),
        asset_symbol: row.get(2),
        chain_id: row.get(3),
        network_name: row.get(4),
        address: row.get(5),
        label: row.get(6),
        last_withdrawn_at: row.get(7),
    }
}

async fn delete_withdrawal_target_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let _write = state.write_lock.lock().await;
    let deleted = sqlx::query("DELETE FROM withdrawal_target_notes WHERE id=?1 AND user_id=?2")
        .bind(id)
        .bind(user_id)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    if deleted.rows_affected() == 0 {
        return Err(ApiError::invalid("withdrawal target note does not exist"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn my_owned_agreements(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PaymentAgreement>>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let rows = sqlx::query("SELECT id,owner_user_id,name,api_key_prefix,created_at,updated_at FROM payment_agreements WHERE owner_user_id=?1 ORDER BY created_at DESC,id DESC")
        .bind(user_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_error)?;
    Ok(Json(rows.into_iter().map(payment_agreement).collect()))
}

async fn create_payment_agreement(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<PaymentAgreementInput>,
) -> Result<Json<PaymentAgreement>, ApiError> {
    let owner_user_id = require_initialized_user(&state, &headers).await?;
    let name = payment_agreement_name(&input.name)?;
    let agreement = PaymentAgreement {
        id: Uuid::new_v4().to_string(),
        owner_user_id,
        name,
        api_key_prefix: "not issued".to_string(),
        created_at: Utc::now().to_rfc3339(),
        updated_at: Utc::now().to_rfc3339(),
    };
    let _write = state.write_lock.lock().await;
    sqlx::query("INSERT INTO payment_agreements(id,owner_user_id,name,api_key_hash,api_key_prefix,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7)")
        .bind(&agreement.id)
        .bind(&agreement.owner_user_id)
        .bind(&agreement.name)
        .bind(payment_agreement_api_key_hash(&new_payment_agreement_api_key()))
        .bind(&agreement.api_key_prefix)
        .bind(&agreement.created_at)
        .bind(&agreement.updated_at)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    Ok(Json(agreement))
}

async fn payment_agreement_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<PaymentAgreementDetail>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let agreement = read_payment_agreement(&state.db, &id).await?;
    let bound: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM payment_agreement_bindings WHERE agreement_id=?1 AND user_id=?2)")
        .bind(&agreement.id)
        .bind(user_id)
        .fetch_one(&state.db)
        .await
        .map_err(db_error)?;
    Ok(Json(PaymentAgreementDetail { agreement, bound }))
}

async fn bind_payment_agreement(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<PaymentAgreementBinding>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let agreement = read_payment_agreement(&state.db, &id).await?;
    let _write = state.write_lock.lock().await;
    let created_at = create_payment_agreement_binding(&state.db, &agreement.id, &user_id).await?;
    Ok(Json(PaymentAgreementBinding {
        agreement,
        created_at,
    }))
}

async fn create_payment_agreement_binding(
    db: &SqlitePool,
    agreement_id: &str,
    user_id: &str,
) -> Result<String, ApiError> {
    let now = Utc::now().to_rfc3339();
    sqlx::query("INSERT OR IGNORE INTO payment_agreement_bindings(agreement_id,user_id,created_at) VALUES(?1,?2,?3)")
        .bind(agreement_id)
        .bind(user_id)
        .bind(&now)
        .execute(db)
        .await
        .map_err(db_error)?;
    sqlx::query_scalar(
        "SELECT created_at FROM payment_agreement_bindings WHERE agreement_id=?1 AND user_id=?2",
    )
    .bind(agreement_id)
    .bind(user_id)
    .fetch_one(db)
    .await
    .map_err(db_error)
}

async fn rotate_payment_agreement_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<PaymentAgreementApiKey>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let _write = state.write_lock.lock().await;
    Ok(Json(
        rotate_payment_agreement_api_key_for_owner(&state.db, &id, &user_id).await?,
    ))
}

async fn rotate_payment_agreement_api_key_for_owner(
    db: &SqlitePool,
    agreement_id: &str,
    owner_user_id: &str,
) -> Result<PaymentAgreementApiKey, ApiError> {
    let agreement = read_payment_agreement(db, agreement_id).await?;
    if agreement.owner_user_id != owner_user_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "payment channel owner access is required",
        ));
    }
    let api_key = new_payment_agreement_api_key();
    let api_key_prefix: String = api_key.chars().take(24).collect();
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE payment_agreements SET api_key_hash=?1,api_key_prefix=?2,updated_at=?3 WHERE id=?4",
    )
    .bind(payment_agreement_api_key_hash(&api_key))
    .bind(&api_key_prefix)
    .bind(&now)
    .bind(&agreement.id)
    .execute(db)
    .await
    .map_err(db_error)?;
    Ok(PaymentAgreementApiKey {
        agreement: PaymentAgreement {
            api_key_prefix,
            updated_at: now,
            ..agreement
        },
        api_key,
    })
}

async fn unbind_payment_agreement(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let _write = state.write_lock.lock().await;
    sqlx::query("DELETE FROM payment_agreement_bindings WHERE agreement_id=?1 AND user_id=?2")
        .bind(id)
        .bind(user_id)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn my_payment_agreement_bindings(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PaymentAgreementBinding>>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let rows = sqlx::query("SELECT a.id,a.owner_user_id,a.name,a.api_key_prefix,a.created_at,a.updated_at,b.created_at FROM payment_agreement_bindings b JOIN payment_agreements a ON a.id=b.agreement_id WHERE b.user_id=?1 ORDER BY b.created_at DESC,a.id DESC")
        .bind(user_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_error)?;
    Ok(Json(
        rows.into_iter()
            .map(|row| PaymentAgreementBinding {
                agreement: payment_agreement_from_columns(&row, 0),
                created_at: row.get(6),
            })
            .collect(),
    ))
}

async fn charge_payment_agreement(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<PaymentAgreementChargeInput>,
) -> Result<Json<PaymentAgreementCharge>, ApiError> {
    let api_key = payment_agreement_api_key(&headers)?;
    let idempotency_key = idempotency_key(&headers)?;
    if input.amount_usd_nanos <= 0 {
        return Err(ApiError::invalid(
            "automatic charge amount must be greater than zero",
        ));
    }
    Uuid::parse_str(&input.user_id)
        .map_err(|_| ApiError::invalid("user_id must be an Auth Mini UUID"))?;
    let reference = payment_agreement_reference(input.reference.as_deref())?;
    let agreement = read_payment_agreement_for_api_key(&state.db, &id, api_key).await?;
    let _write = state.write_lock.lock().await;
    Ok(Json(
        post_payment_agreement_charge(
            &state.db,
            &agreement,
            &input.user_id,
            input.amount_usd_nanos,
            reference.as_deref(),
            &idempotency_key,
        )
        .await?,
    ))
}

/// One atomic batch of automatic charges. The batch's single
/// `Idempotency-Key` covers every item: retrying the same key returns the
/// exact same charges, and a failure changes nothing.
const MAX_PAYMENT_AGREEMENT_CHARGE_BATCH_ITEMS: usize = 500;

#[derive(Debug)]
struct NormalizedPaymentAgreementCharge {
    user_id: String,
    amount_usd_nanos: i64,
    reference: Option<String>,
}

fn normalize_payment_agreement_charge_batch(
    input: &PaymentAgreementChargeBatchInput,
) -> Result<Vec<NormalizedPaymentAgreementCharge>, ApiError> {
    if input.items.is_empty() || input.items.len() > MAX_PAYMENT_AGREEMENT_CHARGE_BATCH_ITEMS {
        return Err(ApiError::invalid(format!(
            "a charge batch must contain 1 to {MAX_PAYMENT_AGREEMENT_CHARGE_BATCH_ITEMS} items"
        )));
    }
    input
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            if item.amount_usd_nanos <= 0 {
                return Err(ApiError::invalid(format!(
                    "items[{index}].amount_usd_nanos must be greater than zero"
                )));
            }
            Uuid::parse_str(&item.user_id).map_err(|_| {
                ApiError::invalid(format!("items[{index}].user_id must be an Auth Mini UUID"))
            })?;
            Ok(NormalizedPaymentAgreementCharge {
                user_id: item.user_id.clone(),
                amount_usd_nanos: item.amount_usd_nanos,
                reference: payment_agreement_reference(item.reference.as_deref())?,
            })
        })
        .collect()
}

async fn charge_payment_agreement_batch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<PaymentAgreementChargeBatchInput>,
) -> Result<Json<PaymentAgreementChargeBatch>, ApiError> {
    let api_key = payment_agreement_api_key(&headers)?;
    let idempotency_key = idempotency_key(&headers)?;
    let items = normalize_payment_agreement_charge_batch(&input)?;
    let agreement = read_payment_agreement_for_api_key(&state.db, &id, api_key).await?;
    let _write = state.write_lock.lock().await;
    Ok(Json(
        post_payment_agreement_charge_batch(&state.db, &agreement, &items, &idempotency_key)
            .await?,
    ))
}

async fn payout_payment_agreement(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<PaymentAgreementPayoutInput>,
) -> Result<Json<PaymentAgreementPayout>, ApiError> {
    let api_key = payment_agreement_api_key(&headers)?;
    let idempotency_key = idempotency_key(&headers)?;
    if input.amount_usd_nanos <= 0 {
        return Err(ApiError::invalid(
            "automatic payout amount must be greater than zero",
        ));
    }
    Uuid::parse_str(&input.user_id)
        .map_err(|_| ApiError::invalid("user_id must be an Auth Mini UUID"))?;
    let reference = payment_agreement_reference(input.reference.as_deref())?;
    let agreement = read_payment_agreement_for_api_key(&state.db, &id, api_key).await?;
    let _write = state.write_lock.lock().await;
    Ok(Json(
        post_payment_agreement_payout(
            &state.db,
            &agreement,
            &input.user_id,
            input.amount_usd_nanos,
            reference.as_deref(),
            &idempotency_key,
        )
        .await?,
    ))
}

async fn payment_agreement_charge_summary(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<PaymentAgreementChargeSummaryInput>,
) -> Result<Json<PaymentAgreementChargeSummary>, ApiError> {
    let api_key = payment_agreement_api_key(&headers)?;
    let agreement = read_payment_agreement_for_api_key(&state.db, &id, api_key).await?;
    let user_ids = payment_agreement_summary_user_ids(input.user_ids)?;
    let payers = payment_agreement_payer_summaries(&state.db, &agreement.id, &user_ids).await?;
    Ok(Json(PaymentAgreementChargeSummary {
        agreement_id: agreement.id,
        payers,
    }))
}

async fn post_payment_agreement_charge(
    db: &SqlitePool,
    agreement: &PaymentAgreement,
    payer_user_id: &str,
    amount_usd_nanos: i64,
    reference: Option<&str>,
    idempotency_key: &str,
) -> Result<PaymentAgreementCharge, ApiError> {
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id FROM payment_agreement_charges WHERE agreement_id=?1 AND idempotency_key=?2",
    )
    .bind(&agreement.id)
    .bind(idempotency_key)
    .fetch_optional(db)
    .await
    .map_err(db_error)?;
    if let Some(existing) = existing {
        return read_payment_agreement_charge(db, &existing).await;
    }
    let bound: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM payment_agreement_bindings WHERE agreement_id=?1 AND user_id=?2)")
        .bind(&agreement.id)
        .bind(payer_user_id)
        .fetch_one(db)
        .await
        .map_err(db_error)?;
    if !bound {
        return Err(ApiError::conflict(
            "this user has not authorized the automatic payment channel",
        ));
    }
    if available_balance(db, payer_user_id).await? < amount_usd_nanos {
        return Err(ApiError::conflict(
            "the user's available USD balance is insufficient",
        ));
    }
    let charge_id = Uuid::new_v4().to_string();
    let payer_ledger_id = Uuid::new_v4().to_string();
    let owner_ledger_id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let note = payment_agreement_ledger_note("Automatic charge", &agreement.name, reference);
    let payer_reference = format!("agreement:{charge_id}:out");
    let owner_reference = format!("agreement:{charge_id}:in");
    let mut tx = db.begin().await.map_err(db_error)?;
    insert_ledger(
        &mut tx,
        LedgerInsert {
            id: &payer_ledger_id,
            user_id: payer_user_id,
            kind: "transfer_out",
            status: "posted",
            asset_id: None,
            amount_usd_nanos,
            balance_delta_usd_nanos: -amount_usd_nanos,
            counterparty_user_id: Some(&agreement.owner_user_id),
            external_reference: Some(&payer_reference),
            note: Some(&note),
            now: &now,
        },
    )
    .await?;
    insert_ledger(
        &mut tx,
        LedgerInsert {
            id: &owner_ledger_id,
            user_id: &agreement.owner_user_id,
            kind: "transfer_in",
            status: "posted",
            asset_id: None,
            amount_usd_nanos,
            balance_delta_usd_nanos: amount_usd_nanos,
            counterparty_user_id: Some(payer_user_id),
            external_reference: Some(&owner_reference),
            note: Some(&note),
            now: &now,
        },
    )
    .await?;
    sqlx::query("INSERT INTO payment_agreement_charges(id,agreement_id,payer_user_id,amount_usd_nanos,payer_ledger_entry_id,owner_ledger_entry_id,idempotency_key,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")
        .bind(&charge_id)
        .bind(&agreement.id)
        .bind(payer_user_id)
        .bind(amount_usd_nanos)
        .bind(&payer_ledger_id)
        .bind(&owner_ledger_id)
        .bind(idempotency_key)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    read_payment_agreement_charge(db, &charge_id).await
}

async fn post_payment_agreement_charge_batch(
    db: &SqlitePool,
    agreement: &PaymentAgreement,
    items: &[NormalizedPaymentAgreementCharge],
    idempotency_key: &str,
) -> Result<PaymentAgreementChargeBatch, ApiError> {
    if let Some(existing) = sqlx::query_scalar::<_, String>(
        "SELECT id FROM payment_agreement_charge_batches WHERE agreement_id=?1 AND idempotency_key=?2",
    )
    .bind(&agreement.id)
    .bind(idempotency_key)
    .fetch_optional(db)
    .await
    .map_err(db_error)?
    {
        return read_payment_agreement_charge_batch(db, &existing).await;
    }
    let bound_users: HashSet<String> =
        sqlx::query_scalar("SELECT user_id FROM payment_agreement_bindings WHERE agreement_id=?1")
            .bind(&agreement.id)
            .fetch_all(db)
            .await
            .map_err(db_error)?
            .into_iter()
            .collect();
    let mut batch_totals: BTreeMap<&str, i64> = BTreeMap::new();
    for item in items {
        if !bound_users.contains(&item.user_id) {
            return Err(ApiError::conflict(format!(
                "user {} has not authorized the automatic payment channel",
                item.user_id
            )));
        }
        let total = batch_totals.entry(item.user_id.as_str()).or_default();
        *total = total.checked_add(item.amount_usd_nanos).ok_or_else(|| {
            ApiError::invalid("the total charge for one user exceeds the supported range")
        })?;
    }
    for (user_id, total) in &batch_totals {
        if available_balance(db, user_id).await? < *total {
            return Err(ApiError::conflict(format!(
                "user {user_id} has insufficient available USD balance for this batch"
            )));
        }
    }
    let batch_id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin().await.map_err(db_error)?;
    sqlx::query("INSERT INTO payment_agreement_charge_batches(id,agreement_id,idempotency_key,created_at) VALUES(?1,?2,?3,?4)")
        .bind(&batch_id)
        .bind(&agreement.id)
        .bind(idempotency_key)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    let mut charges = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let charge_id = Uuid::new_v4().to_string();
        let payer_ledger_id = Uuid::new_v4().to_string();
        let owner_ledger_id = Uuid::new_v4().to_string();
        let note = payment_agreement_ledger_note(
            "Automatic charge",
            &agreement.name,
            item.reference.as_deref(),
        );
        let payer_reference = format!("agreement:{charge_id}:out");
        let owner_reference = format!("agreement:{charge_id}:in");
        insert_ledger(
            &mut tx,
            LedgerInsert {
                id: &payer_ledger_id,
                user_id: &item.user_id,
                kind: "transfer_out",
                status: "posted",
                asset_id: None,
                amount_usd_nanos: item.amount_usd_nanos,
                balance_delta_usd_nanos: -item.amount_usd_nanos,
                counterparty_user_id: Some(&agreement.owner_user_id),
                external_reference: Some(&payer_reference),
                note: Some(&note),
                now: &now,
            },
        )
        .await?;
        insert_ledger(
            &mut tx,
            LedgerInsert {
                id: &owner_ledger_id,
                user_id: &agreement.owner_user_id,
                kind: "transfer_in",
                status: "posted",
                asset_id: None,
                amount_usd_nanos: item.amount_usd_nanos,
                balance_delta_usd_nanos: item.amount_usd_nanos,
                counterparty_user_id: Some(&item.user_id),
                external_reference: Some(&owner_reference),
                note: Some(&note),
                now: &now,
            },
        )
        .await?;
        sqlx::query("INSERT INTO payment_agreement_charges(id,agreement_id,payer_user_id,amount_usd_nanos,payer_ledger_entry_id,owner_ledger_entry_id,idempotency_key,batch_id,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")
            .bind(&charge_id)
            .bind(&agreement.id)
            .bind(&item.user_id)
            .bind(item.amount_usd_nanos)
            .bind(&payer_ledger_id)
            .bind(&owner_ledger_id)
            .bind(format!("{idempotency_key}:{index}"))
            .bind(&batch_id)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        charges.push(PaymentAgreementCharge {
            id: charge_id,
            agreement_id: agreement.id.clone(),
            payer_user_id: item.user_id.clone(),
            owner_user_id: agreement.owner_user_id.clone(),
            amount_usd_nanos: item.amount_usd_nanos,
            amount_usd: format_usd(item.amount_usd_nanos),
            created_at: now.clone(),
        });
    }
    tx.commit().await.map_err(db_error)?;
    Ok(PaymentAgreementChargeBatch {
        id: batch_id,
        agreement_id: agreement.id.clone(),
        created_at: now,
        charges,
    })
}

async fn read_payment_agreement_charge_batch(
    db: &SqlitePool,
    id: &str,
) -> Result<PaymentAgreementChargeBatch, ApiError> {
    let row = sqlx::query("SELECT b.id,b.agreement_id,b.created_at,a.owner_user_id FROM payment_agreement_charge_batches b JOIN payment_agreements a ON a.id=b.agreement_id WHERE b.id=?1")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "automatic charge batch was not recorded",
            )
        })?;
    let batch_id: String = row.get(0);
    let agreement_id: String = row.get(1);
    let created_at: String = row.get(2);
    let owner_user_id: String = row.get(3);
    let rows = sqlx::query("SELECT id,payer_user_id,amount_usd_nanos,created_at FROM payment_agreement_charges WHERE batch_id=?1 ORDER BY rowid")
        .bind(id)
        .fetch_all(db)
        .await
        .map_err(db_error)?;
    let charges = rows
        .into_iter()
        .map(|row| {
            let amount_usd_nanos: i64 = row.get(2);
            PaymentAgreementCharge {
                id: row.get(0),
                agreement_id: agreement_id.clone(),
                payer_user_id: row.get(1),
                owner_user_id: owner_user_id.clone(),
                amount_usd_nanos,
                amount_usd: format_usd(amount_usd_nanos),
                created_at: row.get(3),
            }
        })
        .collect();
    Ok(PaymentAgreementChargeBatch {
        id: batch_id,
        agreement_id,
        created_at,
        charges,
    })
}

async fn post_payment_agreement_payout(
    db: &SqlitePool,
    agreement: &PaymentAgreement,
    recipient_user_id: &str,
    amount_usd_nanos: i64,
    reference: Option<&str>,
    idempotency_key: &str,
) -> Result<PaymentAgreementPayout, ApiError> {
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id FROM payment_agreement_payouts WHERE agreement_id=?1 AND idempotency_key=?2",
    )
    .bind(&agreement.id)
    .bind(idempotency_key)
    .fetch_optional(db)
    .await
    .map_err(db_error)?;
    if let Some(existing) = existing {
        return read_payment_agreement_payout(db, &existing).await;
    }
    let bound: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM payment_agreement_bindings WHERE agreement_id=?1 AND user_id=?2)")
        .bind(&agreement.id)
        .bind(recipient_user_id)
        .fetch_one(db)
        .await
        .map_err(db_error)?;
    if !bound {
        return Err(ApiError::conflict(
            "this user has not authorized the automatic payment channel",
        ));
    }
    if available_balance(db, &agreement.owner_user_id).await? < amount_usd_nanos {
        return Err(ApiError::conflict(
            "the payment channel owner's available USD balance is insufficient",
        ));
    }
    let payout_id = Uuid::new_v4().to_string();
    let owner_ledger_id = Uuid::new_v4().to_string();
    let recipient_ledger_id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let note = payment_agreement_ledger_note("Automatic payout", &agreement.name, reference);
    let owner_reference = format!("agreement_payout:{payout_id}:out");
    let recipient_reference = format!("agreement_payout:{payout_id}:in");
    let mut tx = db.begin().await.map_err(db_error)?;
    insert_ledger(
        &mut tx,
        LedgerInsert {
            id: &owner_ledger_id,
            user_id: &agreement.owner_user_id,
            kind: "transfer_out",
            status: "posted",
            asset_id: None,
            amount_usd_nanos,
            balance_delta_usd_nanos: -amount_usd_nanos,
            counterparty_user_id: Some(recipient_user_id),
            external_reference: Some(&owner_reference),
            note: Some(&note),
            now: &now,
        },
    )
    .await?;
    insert_ledger(
        &mut tx,
        LedgerInsert {
            id: &recipient_ledger_id,
            user_id: recipient_user_id,
            kind: "transfer_in",
            status: "posted",
            asset_id: None,
            amount_usd_nanos,
            balance_delta_usd_nanos: amount_usd_nanos,
            counterparty_user_id: Some(&agreement.owner_user_id),
            external_reference: Some(&recipient_reference),
            note: Some(&note),
            now: &now,
        },
    )
    .await?;
    sqlx::query("INSERT INTO payment_agreement_payouts(id,agreement_id,recipient_user_id,amount_usd_nanos,owner_ledger_entry_id,recipient_ledger_entry_id,idempotency_key,reference,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")
        .bind(&payout_id)
        .bind(&agreement.id)
        .bind(recipient_user_id)
        .bind(amount_usd_nanos)
        .bind(&owner_ledger_id)
        .bind(&recipient_ledger_id)
        .bind(idempotency_key)
        .bind(reference)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    read_payment_agreement_payout(db, &payout_id).await
}

fn payment_agreement_reference(value: Option<&str>) -> Result<Option<String>, ApiError> {
    let value = value.map(str::trim).filter(|value| !value.is_empty());
    if value.is_some_and(|value| value.chars().count() > 120 || value.chars().any(char::is_control))
    {
        return Err(ApiError::invalid(
            "payment reference must contain at most 120 visible characters",
        ));
    }
    Ok(value.map(str::to_string))
}

fn payment_agreement_ledger_note(
    kind: &str,
    agreement_name: &str,
    reference: Option<&str>,
) -> String {
    reference
        .map(|reference| format!("{kind}: {agreement_name} · {reference}"))
        .unwrap_or_else(|| format!("{kind}: {agreement_name}"))
}

fn payment_agreement_summary_user_ids(values: Vec<String>) -> Result<Vec<String>, ApiError> {
    if values.is_empty() || values.len() > 100 {
        return Err(ApiError::invalid(
            "user_ids must contain 1 to 100 Auth Mini UUIDs",
        ));
    }
    let mut seen = HashSet::new();
    let mut user_ids = Vec::with_capacity(values.len());
    for value in values {
        let user_id = value.trim();
        Uuid::parse_str(user_id)
            .map_err(|_| ApiError::invalid("user_ids must contain Auth Mini UUIDs"))?;
        if seen.insert(user_id.to_owned()) {
            user_ids.push(user_id.to_owned());
        }
    }
    Ok(user_ids)
}

async fn payment_agreement_payer_summaries(
    db: &SqlitePool,
    agreement_id: &str,
    user_ids: &[String],
) -> Result<Vec<PaymentAgreementPayerSummary>, ApiError> {
    let mut summaries = Vec::with_capacity(user_ids.len());
    for user_id in user_ids {
        let row = sqlx::query(
            "SELECT EXISTS(SELECT 1 FROM payment_agreement_bindings WHERE agreement_id=?1 AND user_id=?2),COALESCE(SUM(amount_usd_nanos),0),COUNT(*),MAX(created_at) FROM payment_agreement_charges WHERE agreement_id=?1 AND payer_user_id=?2",
        )
        .bind(agreement_id)
        .bind(user_id)
        .fetch_one(db)
        .await
        .map_err(db_error)?;
        let total_paid_usd_nanos: i64 = row.get(1);
        summaries.push(PaymentAgreementPayerSummary {
            user_id: user_id.clone(),
            bound: row.get::<i64, _>(0) != 0,
            total_paid_usd_nanos,
            total_paid_usd: format_usd(total_paid_usd_nanos),
            charge_count: row.get(2),
            last_charged_at: row.get(3),
        });
    }
    Ok(summaries)
}

fn payment_agreement_name(value: &str) -> Result<String, ApiError> {
    let name = value.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err(ApiError::invalid(
            "payment channel name must contain 1 to 80 visible characters",
        ));
    }
    Ok(name.to_string())
}

fn fund_user_name(value: &str) -> Result<String, ApiError> {
    let name = value.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err(ApiError::invalid(
            "fund user name must contain 1 to 80 visible characters",
        ));
    }
    Ok(name.to_string())
}

fn new_fund_user_api_key() -> String {
    let mut bytes = [0_u8; 32];
    thread_rng().fill_bytes(&mut bytes);
    format!("midas_fund_{}", hex::encode(bytes))
}

fn fund_user_api_key_hash(api_key: &str) -> String {
    hex::encode(keccak256(api_key.as_bytes()))
}

fn fund_user_api_key(headers: &HeaderMap) -> Result<&str, ApiError> {
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "a valid fund API key is required"))
}

fn new_payment_agreement_api_key() -> String {
    let mut bytes = [0_u8; 32];
    thread_rng().fill_bytes(&mut bytes);
    format!("midas_agreement_{}", hex::encode(bytes))
}

fn payment_agreement_api_key_hash(api_key: &str) -> String {
    hex::encode(keccak256(api_key.as_bytes()))
}

fn payment_agreement_api_key(headers: &HeaderMap) -> Result<&str, ApiError> {
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "a valid agreement API key is required",
            )
        })
}

async fn read_payment_agreement(db: &SqlitePool, id: &str) -> Result<PaymentAgreement, ApiError> {
    let row = sqlx::query("SELECT id,owner_user_id,name,api_key_prefix,created_at,updated_at FROM payment_agreements WHERE id=?1")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| ApiError::invalid("payment channel does not exist"))?;
    Ok(payment_agreement(row))
}

async fn read_payment_agreement_for_api_key(
    db: &SqlitePool,
    id: &str,
    api_key: &str,
) -> Result<PaymentAgreement, ApiError> {
    let row = sqlx::query("SELECT id,owner_user_id,name,api_key_prefix,created_at,updated_at FROM payment_agreements WHERE id=?1 AND api_key_hash=?2")
        .bind(id)
        .bind(payment_agreement_api_key_hash(api_key))
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "a valid agreement API key is required"))?;
    Ok(payment_agreement(row))
}

fn payment_agreement(row: sqlx::sqlite::SqliteRow) -> PaymentAgreement {
    payment_agreement_from_columns(&row, 0)
}

fn payment_agreement_from_columns(
    row: &sqlx::sqlite::SqliteRow,
    offset: usize,
) -> PaymentAgreement {
    PaymentAgreement {
        id: row.get(offset),
        owner_user_id: row.get(offset + 1),
        name: row.get(offset + 2),
        api_key_prefix: row.get(offset + 3),
        created_at: row.get(offset + 4),
        updated_at: row.get(offset + 5),
    }
}

async fn read_payment_agreement_charge(
    db: &SqlitePool,
    id: &str,
) -> Result<PaymentAgreementCharge, ApiError> {
    let row = sqlx::query("SELECT c.id,c.agreement_id,c.payer_user_id,a.owner_user_id,c.amount_usd_nanos,c.created_at FROM payment_agreement_charges c JOIN payment_agreements a ON a.id=c.agreement_id WHERE c.id=?1")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "automatic charge was not recorded"))?;
    let amount_usd_nanos: i64 = row.get(4);
    Ok(PaymentAgreementCharge {
        id: row.get(0),
        agreement_id: row.get(1),
        payer_user_id: row.get(2),
        owner_user_id: row.get(3),
        amount_usd_nanos,
        amount_usd: format_usd(amount_usd_nanos),
        created_at: row.get(5),
    })
}

async fn read_payment_agreement_payout(
    db: &SqlitePool,
    id: &str,
) -> Result<PaymentAgreementPayout, ApiError> {
    let row = sqlx::query("SELECT p.id,p.agreement_id,p.recipient_user_id,a.owner_user_id,p.amount_usd_nanos,p.reference,p.created_at FROM payment_agreement_payouts p JOIN payment_agreements a ON a.id=p.agreement_id WHERE p.id=?1")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "automatic payout was not recorded"))?;
    let amount_usd_nanos: i64 = row.get(4);
    Ok(PaymentAgreementPayout {
        id: row.get(0),
        agreement_id: row.get(1),
        recipient_user_id: row.get(2),
        owner_user_id: row.get(3),
        amount_usd_nanos,
        amount_usd: format_usd(amount_usd_nanos),
        reference: row.get(5),
        created_at: row.get(6),
    })
}

async fn my_address_book(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AddressBookEntry>>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let rows = sqlx::query("SELECT id,chain_id,label,address,created_at,updated_at FROM address_book_entries WHERE user_id=?1 ORDER BY chain_id,label COLLATE NOCASE,id")
        .bind(user_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_error)?;
    rows.into_iter()
        .map(address_book_entry)
        .collect::<Result<Vec<_>, _>>()
        .map(Json)
}

async fn create_address_book_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<AddressBookEntryInput>,
) -> Result<Json<AddressBookEntry>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let network = builtin_network(input.chain_id)
        .ok_or_else(|| ApiError::invalid("the address book network is not supported"))?;
    let label = address_book_label(&input.label)?;
    let address = parse_evm_address(&input.address, "address")?;
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let _write = state.write_lock.lock().await;
    let created = sqlx::query("INSERT OR IGNORE INTO address_book_entries(id,user_id,chain_id,label,address,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?6)")
        .bind(&id)
        .bind(&user_id)
        .bind(network.chain_id)
        .bind(&label)
        .bind(&address)
        .bind(&now)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    if created.rows_affected() == 0 {
        return Err(ApiError::conflict(
            "this address is already in the address book for the selected network",
        ));
    }
    Ok(Json(AddressBookEntry {
        id,
        chain_id: network.chain_id,
        chain_name: network.name.to_string(),
        label,
        address,
        created_at: now.clone(),
        updated_at: now,
    }))
}

async fn update_address_book_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<AddressBookEntryUpdate>,
) -> Result<Json<AddressBookEntry>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let label = address_book_label(&input.label)?;
    let now = Utc::now().to_rfc3339();
    let _write = state.write_lock.lock().await;
    let updated = sqlx::query(
        "UPDATE address_book_entries SET label=?1,updated_at=?2 WHERE id=?3 AND user_id=?4",
    )
    .bind(&label)
    .bind(&now)
    .bind(&id)
    .bind(&user_id)
    .execute(&state.db)
    .await
    .map_err(db_error)?;
    if updated.rows_affected() == 0 {
        return Err(ApiError::invalid("address book entry does not exist"));
    }
    read_address_book_entry(&state.db, &user_id, &id)
        .await
        .map(Json)
}

async fn delete_address_book_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let _write = state.write_lock.lock().await;
    let used: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM withdrawals WHERE user_id=?1 AND address_book_entry_id=?2",
    )
    .bind(&user_id)
    .bind(&id)
    .fetch_one(&state.db)
    .await
    .map_err(db_error)?;
    if used > 0 {
        return Err(ApiError::conflict(
            "an address used by a withdrawal cannot be removed",
        ));
    }
    let deleted = sqlx::query("DELETE FROM address_book_entries WHERE id=?1 AND user_id=?2")
        .bind(&id)
        .bind(&user_id)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    if deleted.rows_affected() == 0 {
        return Err(ApiError::invalid("address book entry does not exist"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn read_withdrawal_availability(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WithdrawalAvailabilityQuery>,
) -> Result<Json<basevault::WithdrawalAvailability>, ApiError> {
    require_internal_user(&state, &headers).await?;
    let availability =
        compute_withdrawal_availability(&state, &query.asset_id, query.amount_usd_nanos).await?;
    Ok(Json(availability))
}

async fn compute_withdrawal_availability(
    state: &AppState,
    asset_id: &str,
    amount_usd_nanos: Option<i64>,
) -> Result<basevault::WithdrawalAvailability, ApiError> {
    let asset = builtin_asset(asset_id)
        .ok_or_else(|| ApiError::invalid("the withdrawal asset is not supported"))?;
    let rail = asset
        .rail
        .filter(|_| asset.default_withdrawal_enabled)
        .ok_or_else(|| ApiError::invalid("the withdrawal asset is not supported"))?;
    let network_name = builtin_network(asset.chain_id)
        .map(|network| network.name)
        .unwrap_or("Unknown");
    let client = match load_basevault_client(&state.db).await {
        Ok(client) => client,
        Err(basevault::BaseVaultError::NotConfigured) => {
            return Ok(basevault::unavailable_availability(
                asset.id,
                rail,
                asset.chain_id,
                network_name,
                "not_configured",
            ));
        }
        Err(_) => {
            return Ok(basevault::unavailable_availability(
                asset.id,
                rail,
                asset.chain_id,
                network_name,
                "rpc_unavailable",
            ));
        }
    };
    let reserve = match fetch_cached_reserve(state, &client).await {
        Ok(reserve) => reserve,
        Err(_) => {
            return Ok(basevault::unavailable_availability(
                asset.id,
                rail,
                asset.chain_id,
                network_name,
                "rpc_unavailable",
            ));
        }
    };
    let unsubmitted_raw = load_unsubmitted_withdrawal_raw(&state.db).await?;
    let (cctp_quote, cctp_quote_error) = if basevault::is_cctp_rail(rail) {
        if let Some(nanos) = amount_usd_nanos.filter(|value| *value > 0) {
            match basevault::usd_nanos_to_usdc_raw(nanos) {
                Ok(raw) => match client.cctp_quote(rail, raw).await {
                    Ok(quote) => (Some(quote), None),
                    Err(err) => (None, Some(err.message())),
                },
                Err(err) => (None, Some(err.to_string())),
            }
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    Ok(basevault::build_availability_from_reserve(
        basevault::AvailabilityContext {
            asset_id: asset.id,
            rail,
            chain_id: asset.chain_id,
            network_name,
            unsubmitted_midas_raw: unsubmitted_raw,
            cctp_quote,
            cctp_quote_error,
        },
        &reserve,
    ))
}

async fn fetch_cached_reserve(
    state: &AppState,
    client: &basevault::BaseVaultClient,
) -> Result<basevault::ReserveResponse, basevault::BaseVaultError> {
    if let Some(cached) = state.reserve_cache.lock().await.get(client.base_url()) {
        return Ok(cached);
    }
    let fresh = client.reserve().await?;
    state
        .reserve_cache
        .lock()
        .await
        .set(client.base_url().to_string(), fresh.clone());
    Ok(fresh)
}

async fn load_unsubmitted_withdrawal_raw(db: &SqlitePool) -> Result<i64, ApiError> {
    let nanos: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_usd_nanos),0) FROM withdrawals WHERE status='awaiting_signer' AND basevault_voucher_json IS NULL",
    )
    .fetch_one(db)
    .await
    .map_err(db_error)?;
    Ok((nanos / basevault::USD_NANOS_PER_USDC_RAW).max(0))
}

async fn create_withdrawal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<WithdrawalRequest>,
) -> Result<Json<WithdrawalResponse>, ApiError> {
    let user_id = require_internal_user(&state, &headers).await?;
    let idempotency_key = idempotency_key(&headers)?;
    Ok(Json(
        post_withdrawal(&state, &user_id, &input, &idempotency_key).await?,
    ))
}

async fn post_withdrawal(
    state: &AppState,
    user_id: &str,
    input: &WithdrawalRequest,
    idempotency_key: &str,
) -> Result<WithdrawalResponse, ApiError> {
    let amount_usdc_raw =
        basevault::usd_nanos_to_usdc_raw(input.amount_usd_nanos).map_err(ApiError::invalid)?;
    let asset = builtin_asset(&input.asset_id)
        .filter(|asset| asset.default_withdrawal_enabled && asset.rail.is_some())
        .ok_or_else(|| ApiError::invalid("the withdrawal asset is not supported"))?;
    let rail = asset.rail.expect("enabled withdrawal asset has rail");
    let destination_address = parse_evm_address(&input.destination_address, "destination_address")?;

    let _withdrawal = state.withdrawal_lock.lock().await;
    if let Some(existing) =
        operation_resource(&state.db, user_id, "withdrawal", idempotency_key).await?
    {
        return read_withdrawal_response(&state.db, &existing).await;
    }

    let client = load_basevault_client(&state.db)
        .await
        .map_err(|err| match err {
            basevault::BaseVaultError::NotConfigured => ApiError::conflict("not_configured"),
            other => basevault_error(other),
        })?;
    let reserve = client
        .reserve()
        .await
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "rpc_unavailable"))?;
    let unsubmitted_raw = load_unsubmitted_withdrawal_raw(&state.db).await?;
    let network_name = builtin_network(asset.chain_id)
        .map(|network| network.name)
        .unwrap_or("Unknown");
    let availability = basevault::build_availability_from_reserve(
        basevault::AvailabilityContext {
            asset_id: asset.id,
            rail,
            chain_id: asset.chain_id,
            network_name,
            unsubmitted_midas_raw: unsubmitted_raw,
            cctp_quote: None,
            cctp_quote_error: None,
        },
        &reserve,
    );
    if availability.status != "ready" {
        return Err(ApiError::conflict(
            availability.reason.unwrap_or("insufficient_liquidity"),
        ));
    }
    let capacity_nanos = availability.available_usd_nanos.parse::<i64>().unwrap_or(0);
    if input.amount_usd_nanos > capacity_nanos {
        return Err(ApiError::conflict("insufficient_liquidity"));
    }

    let cctp_quote = if basevault::is_cctp_rail(rail) {
        Some(
            client
                .cctp_quote(rail, amount_usdc_raw)
                .await
                .map_err(basevault_error)?,
        )
    } else {
        None
    };

    let withdrawal_id = {
        let _write = state.write_lock.lock().await;
        if let Some(existing) =
            operation_resource(&state.db, user_id, "withdrawal", idempotency_key).await?
        {
            return read_withdrawal_response(&state.db, &existing).await;
        }
        if available_balance(&state.db, user_id).await? < input.amount_usd_nanos {
            return Err(ApiError::conflict(
                "the available USD balance is insufficient",
            ));
        }
        let withdrawal_id = Uuid::new_v4().to_string();
        let ledger_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let mut tx = state.db.begin().await.map_err(db_error)?;
        let withdrawal_reference = format!("withdrawal:{withdrawal_id}");
        insert_ledger(
            &mut tx,
            LedgerInsert {
                id: &ledger_id,
                user_id,
                kind: "withdrawal",
                status: "pending",
                asset_id: Some(asset.id),
                amount_usd_nanos: input.amount_usd_nanos,
                balance_delta_usd_nanos: -input.amount_usd_nanos,
                counterparty_user_id: None,
                external_reference: Some(&withdrawal_reference),
                note: input.note.as_deref(),
                now: &now,
            },
        )
        .await?;
        sqlx::query(
            "INSERT INTO withdrawals(id,user_id,asset_id,ledger_entry_id,address_book_entry_id,destination_address,amount_usd_nanos,basevault_rail,basevault_status,cctp_estimated_fee_usdc_raw,cctp_estimated_receive_usdc_raw,status,created_at,updated_at) VALUES(?1,?2,?3,?4,NULL,?5,?6,?7,'pending',?8,?9,'awaiting_signer',?10,?10)",
        )
        .bind(&withdrawal_id)
        .bind(user_id)
        .bind(asset.id)
        .bind(&ledger_id)
        .bind(&destination_address)
        .bind(input.amount_usd_nanos)
        .bind(rail)
        .bind(cctp_quote.as_ref().map(|q| q.estimated_cctp_fee_usdc_raw))
        .bind(cctp_quote.as_ref().map(|q| q.estimated_receive_usdc_raw))
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        let operation_id = Uuid::new_v4().to_string();
        insert_operation(
            &mut tx,
            OperationInsert {
                id: &operation_id,
                user_id,
                kind: "withdrawal",
                idempotency_key,
                resource_id: &withdrawal_id,
                status: "accepted",
                now: &now,
            },
        )
        .await?;
        tx.commit().await.map_err(db_error)?;
        withdrawal_id
    };

    state.reserve_cache.lock().await.invalidate();
    let payload = basevault::CreateWithdrawalPayload {
        id: &withdrawal_id,
        rail,
        mode: "relay",
        recipient: &destination_address,
        amount_usdc_raw,
    };
    match client.create_withdrawal(&payload).await {
        Ok(created) => {
            apply_basevault_withdrawal_update(state, &withdrawal_id, &created.withdrawal).await?;
            if matches!(created.withdrawal.status.as_str(), "pending" | "submitted") {
                spawn_withdrawal_watcher(state.clone(), withdrawal_id.clone());
            }
        }
        Err(err) if err.is_client_rejection() => {
            let message = err.message();
            settle_withdrawal(state, &withdrawal_id, false, Some(&message)).await?;
            return Err(basevault_error(err));
        }
        Err(err) => {
            record_withdrawal_error(&state.db, &state.write_lock, &withdrawal_id, &err.message())
                .await?;
            spawn_withdrawal_watcher(state.clone(), withdrawal_id.clone());
        }
    }
    read_withdrawal_response(&state.db, &withdrawal_id).await
}

async fn my_withdrawals(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<WithdrawalResponse>>, ApiError> {
    let user_id = require_internal_user(&state, &headers).await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM withdrawals WHERE user_id=?1 ORDER BY created_at DESC,id DESC LIMIT 100",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    .map_err(db_error)?;
    let mut withdrawals = Vec::with_capacity(ids.len());
    for id in ids {
        withdrawals.push(read_withdrawal_response(&state.db, &id).await?);
    }
    Ok(Json(withdrawals))
}

async fn save_withdrawal_destination(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<WithdrawalAddressBookInput>,
) -> Result<Json<AddressBookEntry>, ApiError> {
    let user_id = require_initialized_user(&state, &headers).await?;
    let label = address_book_label(&input.label)?;
    let _write = state.write_lock.lock().await;
    Ok(Json(
        save_withdrawal_destination_for_user(&state.db, &user_id, &id, &label).await?,
    ))
}

async fn save_withdrawal_destination_for_user(
    db: &SqlitePool,
    user_id: &str,
    id: &str,
    label: &str,
) -> Result<AddressBookEntry, ApiError> {
    let withdrawal = sqlx::query(
        "SELECT a.chain_id,w.destination_address,w.address_book_entry_id FROM withdrawals w JOIN supported_assets a ON a.id=w.asset_id WHERE w.id=?1 AND w.user_id=?2",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(db)
    .await
    .map_err(db_error)?
    .ok_or_else(|| ApiError::invalid("withdrawal does not exist"))?;
    let chain_id: i64 = withdrawal.get(0);
    let destination_address: String = withdrawal.get(1);
    let linked_entry_id: Option<String> = withdrawal.get(2);
    if let Some(entry_id) = linked_entry_id {
        return read_address_book_entry(db, user_id, &entry_id).await;
    }
    let entry_id: Option<String> = sqlx::query_scalar(
        "SELECT id FROM address_book_entries WHERE user_id=?1 AND chain_id=?2 AND address=?3",
    )
    .bind(user_id)
    .bind(chain_id)
    .bind(&destination_address)
    .fetch_optional(db)
    .await
    .map_err(db_error)?;
    let entry_id = match entry_id {
        Some(entry_id) => entry_id,
        None => {
            let entry_id = Uuid::new_v4().to_string();
            let now = Utc::now().to_rfc3339();
            sqlx::query(
                "INSERT INTO address_book_entries(id,user_id,chain_id,label,address,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?6)",
            )
            .bind(&entry_id)
            .bind(user_id)
            .bind(chain_id)
            .bind(label)
            .bind(&destination_address)
            .bind(&now)
            .execute(db)
            .await
            .map_err(db_error)?;
            entry_id
        }
    };
    sqlx::query(
        "UPDATE withdrawals SET address_book_entry_id=?1,updated_at=?2 WHERE id=?3 AND user_id=?4",
    )
    .bind(&entry_id)
    .bind(Utc::now().to_rfc3339())
    .bind(id)
    .bind(user_id)
    .execute(db)
    .await
    .map_err(db_error)?;
    read_address_book_entry(db, user_id, &entry_id).await
}

async fn finalize_withdrawal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<WithdrawalResponse>, ApiError> {
    let user_id = require_internal_user(&state, &headers).await?;
    let owner: Option<String> = sqlx::query_scalar("SELECT user_id FROM withdrawals WHERE id=?1")
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .map_err(db_error)?;
    match owner.as_deref() {
        Some(owner) if owner == user_id => {}
        Some(_) => return Err(ApiError::forbidden()),
        None => return Err(ApiError::invalid("withdrawal does not exist")),
    }
    sync_withdrawal_with_basevault(&state, &id).await?;
    Ok(Json(read_withdrawal_response(&state.db, &id).await?))
}

async fn list_fund_users(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<FundUser>>, ApiError> {
    require_root(&state, &headers).await?;
    Ok(Json(load_fund_users(&state.db).await?))
}

async fn create_fund_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<FundUserInput>,
) -> Result<Json<FundUserApiKey>, ApiError> {
    let manager_user_id = require_root(&state, &headers).await?;
    let name = fund_user_name(&input.name)?;
    let user_id = Uuid::new_v4().to_string();
    let api_key = new_fund_user_api_key();
    let api_key_prefix: String = api_key.chars().take(24).collect();
    let now = Utc::now().to_rfc3339();
    let _write = state.write_lock.lock().await;
    let mut tx = state.db.begin().await.map_err(db_error)?;
    sqlx::query("INSERT INTO users(id,kind,name,manager_user_id,status,created_at) VALUES(?1,'fund',?2,?3,'active',?4)")
        .bind(&user_id)
        .bind(&name)
        .bind(&manager_user_id)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    sqlx::query("INSERT INTO fund_user_api_keys(user_id,api_key_hash,api_key_prefix,created_at,rotated_at) VALUES(?1,?2,?3,?4,?4)")
        .bind(&user_id)
        .bind(fund_user_api_key_hash(&api_key))
        .bind(&api_key_prefix)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    Ok(Json(FundUserApiKey {
        user: read_fund_user(&state.db, &user_id).await?,
        api_key,
    }))
}

async fn rotate_fund_user_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<FundUserApiKey>, ApiError> {
    require_root(&state, &headers).await?;
    let api_key = new_fund_user_api_key();
    let api_key_prefix: String = api_key.chars().take(24).collect();
    let now = Utc::now().to_rfc3339();
    let _write = state.write_lock.lock().await;
    let changed = sqlx::query("UPDATE fund_user_api_keys SET api_key_hash=?1,api_key_prefix=?2,rotated_at=?3 WHERE user_id=?4 AND EXISTS(SELECT 1 FROM users WHERE id=?4 AND kind='fund' AND status='active')")
        .bind(fund_user_api_key_hash(&api_key))
        .bind(&api_key_prefix)
        .bind(&now)
        .bind(&id)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    if changed.rows_affected() != 1 {
        return Err(ApiError::invalid("fund user does not exist"));
    }
    Ok(Json(FundUserApiKey {
        user: read_fund_user(&state.db, &id).await?,
        api_key,
    }))
}

async fn fund_user_ledger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<LedgerEntry>>, ApiError> {
    require_root(&state, &headers).await?;
    read_fund_user(&state.db, &id).await?;
    Ok(Json(load_user_ledger(&state.db, &id).await?))
}

// A root operator funds and drains an application's fund account from the same
// admin surface that already creates it. The withdrawal itself is the ordinary
// one: it debits that fund account's USD ledger and the custody wallet signs it.
async fn create_fund_user_withdrawal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<WithdrawalRequest>,
) -> Result<Json<WithdrawalResponse>, ApiError> {
    require_root(&state, &headers).await?;
    require_fund_account(&state.db, &id).await?;
    let idempotency_key = idempotency_key(&headers)?;
    Ok(Json(
        post_withdrawal(&state, &id, &input, &idempotency_key).await?,
    ))
}

async fn require_fund_account(db: &SqlitePool, user_id: &str) -> Result<(), ApiError> {
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM users WHERE id=?1 AND status='active'")
            .bind(user_id)
            .fetch_optional(db)
            .await
            .map_err(db_error)?;
    match kind.as_deref() {
        Some("fund") => Ok(()),
        Some(_) => Err(ApiError::invalid(
            "only a fund user can be withdrawn from this endpoint",
        )),
        None => Err(ApiError::invalid("fund user does not exist")),
    }
}

async fn load_fund_users(db: &SqlitePool) -> Result<Vec<FundUser>, ApiError> {
    let rows = sqlx::query("SELECT u.id,u.name,k.api_key_prefix,u.created_at FROM users u JOIN fund_user_api_keys k ON k.user_id=u.id WHERE u.kind='fund' AND u.status='active' ORDER BY u.created_at DESC,u.id DESC")
        .fetch_all(db)
        .await
        .map_err(db_error)?;
    let mut users = Vec::with_capacity(rows.len());
    for row in rows {
        let user_id: String = row.get(0);
        let available_usd_nanos = available_balance(db, &user_id).await?;
        users.push(FundUser {
            id: user_id,
            name: row.get(1),
            api_key_prefix: row.get(2),
            created_at: row.get(3),
            available_usd_nanos,
            available_usd: format_usd(available_usd_nanos),
        });
    }
    Ok(users)
}

async fn read_fund_user(db: &SqlitePool, user_id: &str) -> Result<FundUser, ApiError> {
    let row = sqlx::query("SELECT u.id,u.name,k.api_key_prefix,u.created_at FROM users u JOIN fund_user_api_keys k ON k.user_id=u.id WHERE u.id=?1 AND u.kind='fund' AND u.status='active'")
        .bind(user_id)
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| ApiError::invalid("fund user does not exist"))?;
    let id: String = row.get(0);
    let available_usd_nanos = available_balance(db, &id).await?;
    Ok(FundUser {
        id,
        name: row.get(1),
        api_key_prefix: row.get(2),
        created_at: row.get(3),
        available_usd_nanos,
        available_usd: format_usd(available_usd_nanos),
    })
}

async fn list_admin_balances(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AdminBalancesResponse>, ApiError> {
    require_root(&state, &headers).await?;
    Ok(Json(load_admin_balances(&state.db).await?))
}

async fn load_admin_balances(db: &SqlitePool) -> Result<AdminBalancesResponse, ApiError> {
    let rows = sqlx::query("SELECT id,created_at FROM users ORDER BY created_at DESC,id DESC")
        .fetch_all(db)
        .await
        .map_err(db_error)?;
    let mut users = Vec::with_capacity(rows.len());
    for row in rows {
        let user_id: String = row.get(0);
        let available_usd_nanos = available_balance(db, &user_id).await?;
        users.push(AdminUserBalance {
            user_id,
            created_at: row.get(1),
            available_usd_nanos,
            available_usd: format_usd(available_usd_nanos),
        });
    }
    users.sort_by(|a, b| {
        b.available_usd_nanos
            .cmp(&a.available_usd_nanos)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.user_id.cmp(&a.user_id))
    });
    let funded_user_count = users
        .iter()
        .filter(|user| user.available_usd_nanos > 0)
        .count() as i64;
    let total_available_usd_nanos: i64 = users.iter().map(|user| user.available_usd_nanos).sum();
    Ok(AdminBalancesResponse {
        summary: AdminBalanceSummary {
            user_count: users.len() as i64,
            funded_user_count,
            total_available_usd_nanos,
            total_available_usd: format_usd(total_available_usd_nanos),
        },
        users,
    })
}

async fn create_admin_adjustment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<AdminAdjustmentInput>,
) -> Result<Json<AdminLedgerEntry>, ApiError> {
    let operator = require_root(&state, &headers).await?;
    Uuid::parse_str(&input.user_id)
        .map_err(|_| ApiError::invalid("user_id must be a Midas UUID"))?;
    let _write = state.write_lock.lock().await;
    Ok(Json(
        post_admin_adjustment(&state.db, &operator, &input).await?,
    ))
}

async fn post_admin_adjustment(
    db: &SqlitePool,
    operator_user_id: &str,
    input: &AdminAdjustmentInput,
) -> Result<AdminLedgerEntry, ApiError> {
    let delta = input.amount_usd_nanos;
    let amount = delta
        .checked_abs()
        .filter(|amount| *amount > 0)
        .ok_or_else(|| {
            ApiError::invalid("adjustment amount must be a non-zero USD nanodollar amount")
        })?;
    let target: Option<String> = sqlx::query_scalar("SELECT id FROM users WHERE id=?1")
        .bind(&input.user_id)
        .fetch_optional(db)
        .await
        .map_err(db_error)?;
    if target.is_none() {
        return Err(ApiError::invalid("adjustment target user does not exist"));
    }
    let note = input
        .note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty());
    let entry_id = Uuid::new_v4().to_string();
    let reference = format!("adjustment:{entry_id}");
    let now = Utc::now().to_rfc3339();
    let mut tx = db.begin().await.map_err(db_error)?;
    insert_ledger(
        &mut tx,
        LedgerInsert {
            id: &entry_id,
            user_id: &input.user_id,
            kind: "adjustment",
            status: "posted",
            asset_id: None,
            amount_usd_nanos: amount,
            balance_delta_usd_nanos: delta,
            counterparty_user_id: None,
            external_reference: Some(&reference),
            note,
            now: &now,
        },
    )
    .await?;
    let adjustment_id = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO adjustments(id,user_id,operator_user_id,ledger_entry_id,created_at) VALUES(?1,?2,?3,?4,?5)")
        .bind(&adjustment_id)
        .bind(&input.user_id)
        .bind(operator_user_id)
        .bind(&entry_id)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    read_admin_ledger_entry(db, &entry_id).await
}

async fn read_admin_ledger_entry(db: &SqlitePool, id: &str) -> Result<AdminLedgerEntry, ApiError> {
    sqlx::query("SELECT e.id,e.user_id,e.counterparty_user_id,e.kind,e.status,e.amount_usd_nanos,e.balance_delta_usd_nanos,e.created_at,e.posted_at,e.external_reference,e.note,a.symbol,a.chain_id,n.name,COALESCE(d.transaction_hash,w.transaction_hash),x.operator_user_id,e.pre_balance_usd_nanos,e.post_balance_usd_nanos FROM ledger_entries e LEFT JOIN supported_assets a ON a.id=e.asset_id LEFT JOIN evm_networks n ON n.chain_id=a.chain_id LEFT JOIN deposits d ON d.ledger_entry_id=e.id LEFT JOIN withdrawals w ON w.ledger_entry_id=e.id LEFT JOIN adjustments x ON x.ledger_entry_id=e.id WHERE e.id=?1")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .map(admin_ledger_entry)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "adjustment ledger entry was not created",
            )
        })
}

fn admin_ledger_entry(row: sqlx::sqlite::SqliteRow) -> AdminLedgerEntry {
    AdminLedgerEntry {
        id: row.get(0),
        user_id: row.get(1),
        counterparty_user_id: row.get(2),
        operator_user_id: row.get(15),
        pre_balance_usd_nanos: row.get(16),
        post_balance_usd_nanos: row.get(17),
        kind: row.get(3),
        status: row.get(4),
        amount_usd_nanos: row.get(5),
        balance_delta_usd_nanos: row.get(6),
        created_at: row.get(7),
        posted_at: row.get(8),
        external_reference: row.get(9),
        note: row.get(10),
        asset_symbol: row.get(11),
        chain_id: row.get(12),
        network_name: row.get(13),
        transaction_hash: row.get(14),
    }
}

async fn list_admin_ledger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AdminLedgerQuery>,
) -> Result<Json<AdminLedgerPage>, ApiError> {
    require_root(&state, &headers).await?;
    Ok(Json(
        load_admin_ledger(&state.db, admin_ledger_filters(query)?).await?,
    ))
}

fn admin_ledger_filters(query: AdminLedgerQuery) -> Result<AdminLedgerFilters, ApiError> {
    let kind = admin_ledger_filter(
        query.kind,
        &[
            "deposit",
            "withdrawal",
            "transfer_in",
            "transfer_out",
            "adjustment",
        ],
        "kind",
    )?;
    let status = admin_ledger_filter(
        query.status,
        &["pending", "posted", "rejected", "disabled"],
        "status",
    )?;
    let user_id = query
        .user_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(user_id) = user_id.as_deref() {
        Uuid::parse_str(user_id)
            .map_err(|_| ApiError::invalid("user_id must be an Auth Mini UUID"))?;
    }
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::invalid("limit must be between 1 and 100"));
    }
    let offset = query.offset.unwrap_or(0);
    if offset < 0 {
        return Err(ApiError::invalid("offset must not be negative"));
    }
    Ok(AdminLedgerFilters {
        kind,
        status,
        user_id,
        limit,
        offset,
    })
}

fn admin_ledger_filter(
    value: Option<String>,
    allowed: &[&str],
    name: &str,
) -> Result<Option<String>, ApiError> {
    let value = value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(value) = value.as_deref()
        && !allowed.contains(&value)
    {
        return Err(ApiError::invalid(format!("{name} is not supported")));
    }
    Ok(value)
}

async fn load_admin_ledger(
    db: &SqlitePool,
    filters: AdminLedgerFilters,
) -> Result<AdminLedgerPage, ApiError> {
    let kind = filters.kind.as_deref();
    let status = filters.status.as_deref();
    let user_id = filters.user_id.as_deref();
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ledger_entries e WHERE (?1 IS NULL OR e.kind=?1) AND (?2 IS NULL OR e.status=?2) AND (?3 IS NULL OR e.user_id=?3)")
        .bind(kind)
        .bind(status)
        .bind(user_id)
        .fetch_one(db)
        .await
        .map_err(db_error)?;
    let rows = sqlx::query("SELECT e.id,e.user_id,e.counterparty_user_id,e.kind,e.status,e.amount_usd_nanos,e.balance_delta_usd_nanos,e.created_at,e.posted_at,e.external_reference,e.note,a.symbol,a.chain_id,n.name,COALESCE(d.transaction_hash,w.transaction_hash),x.operator_user_id,e.pre_balance_usd_nanos,e.post_balance_usd_nanos FROM ledger_entries e LEFT JOIN supported_assets a ON a.id=e.asset_id LEFT JOIN evm_networks n ON n.chain_id=a.chain_id LEFT JOIN deposits d ON d.ledger_entry_id=e.id LEFT JOIN withdrawals w ON w.ledger_entry_id=e.id LEFT JOIN adjustments x ON x.ledger_entry_id=e.id WHERE (?1 IS NULL OR e.kind=?1) AND (?2 IS NULL OR e.status=?2) AND (?3 IS NULL OR e.user_id=?3) ORDER BY e.created_at DESC,e.id DESC LIMIT ?4 OFFSET ?5")
        .bind(kind)
        .bind(status)
        .bind(user_id)
        .bind(filters.limit)
        .bind(filters.offset)
        .fetch_all(db)
        .await
        .map_err(db_error)?;
    Ok(AdminLedgerPage {
        entries: rows.into_iter().map(admin_ledger_entry).collect(),
        total,
        limit: filters.limit,
        offset: filters.offset,
    })
}

async fn read_transfer_response(db: &SqlitePool, id: &str) -> Result<TransferResponse, ApiError> {
    let row = sqlx::query(
        "SELECT id,recipient_user_id,amount_usd_nanos FROM internal_transfers WHERE id=?1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(db_error)?
    .ok_or_else(|| ApiError::invalid("transfer does not exist"))?;
    let amount_usd_nanos: i64 = row.get(2);
    Ok(TransferResponse {
        id: row.get(0),
        recipient_user_id: row.get(1),
        amount_usd_nanos,
        amount_usd: format_usd(amount_usd_nanos),
        status: "posted",
    })
}

async fn sync_withdrawal_with_basevault(
    state: &AppState,
    withdrawal_id: &str,
) -> Result<(), ApiError> {
    let row = sqlx::query(
        "SELECT destination_address,amount_usd_nanos,basevault_rail,basevault_voucher_json,status FROM withdrawals WHERE id=?1",
    )
    .bind(withdrawal_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_error)?
    .ok_or_else(|| ApiError::invalid("withdrawal does not exist"))?;
    let status: String = row.get(4);
    if status == "completed" || status == "failed" {
        return Ok(());
    }
    let Some(rail): Option<String> = row.get(2) else {
        return Err(ApiError::conflict(
            "this legacy withdrawal is not managed by BaseVault",
        ));
    };
    let destination_address: String = row.get(0);
    let amount_usd_nanos: i64 = row.get(1);
    let voucher_json: Option<String> = row.get(3);
    let client = load_basevault_client(&state.db)
        .await
        .map_err(basevault_error)?;
    let _withdrawal = state.withdrawal_lock.lock().await;
    let updated = if voucher_json.is_none() {
        let amount_usdc_raw =
            basevault::usd_nanos_to_usdc_raw(amount_usd_nanos).map_err(ApiError::invalid)?;
        let payload = basevault::CreateWithdrawalPayload {
            id: withdrawal_id,
            rail: &rail,
            mode: "relay",
            recipient: &destination_address,
            amount_usdc_raw,
        };
        match client.create_withdrawal(&payload).await {
            Ok(resp) => resp.withdrawal,
            Err(err) if err.is_client_rejection() => {
                let message = err.message();
                settle_withdrawal(state, withdrawal_id, false, Some(&message)).await?;
                return Err(basevault_error(err));
            }
            Err(err) => {
                record_withdrawal_error(
                    &state.db,
                    &state.write_lock,
                    withdrawal_id,
                    &err.message(),
                )
                .await?;
                return Err(basevault_error(err));
            }
        }
    } else {
        match client.refresh_withdrawal(withdrawal_id).await {
            Ok(resp) => resp.withdrawal,
            Err(err) => {
                record_withdrawal_error(
                    &state.db,
                    &state.write_lock,
                    withdrawal_id,
                    &err.message(),
                )
                .await?;
                return Err(basevault_error(err));
            }
        }
    };
    apply_basevault_withdrawal_update(state, withdrawal_id, &updated).await
}

async fn apply_basevault_withdrawal_update(
    state: &AppState,
    withdrawal_id: &str,
    bv: &basevault::BaseVaultWithdrawal,
) -> Result<(), ApiError> {
    let now = Utc::now().to_rfc3339();
    let voucher_json = bv
        .voucher
        .as_ref()
        .and_then(|value| serde_json::to_string(value).ok());
    let next_midas_status = match bv.status.as_str() {
        "confirmed" => "completed",
        "failed" => "failed",
        "submitted" | "self_claim" => "submitted",
        _ => "awaiting_signer",
    };
    {
        let _write = state.write_lock.lock().await;
        sqlx::query(
            "UPDATE withdrawals SET transaction_hash=COALESCE(?1,transaction_hash),basevault_status=?2,cctp_dest_tx_hash=COALESCE(?3,cctp_dest_tx_hash),cctp_forward_state=COALESCE(?4,cctp_forward_state),basevault_voucher_json=COALESCE(?5,basevault_voucher_json),last_error=?6,status=CASE WHEN status IN ('completed','failed') THEN status ELSE ?7 END,updated_at=?8 WHERE id=?9",
        )
        .bind(&bv.tx_hash)
        .bind(&bv.status)
        .bind(&bv.cctp_dest_tx_hash)
        .bind(&bv.cctp_forward_state)
        .bind(&voucher_json)
        .bind(&bv.last_error)
        .bind(next_midas_status)
        .bind(&now)
        .bind(withdrawal_id)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    }
    if bv.status == "confirmed" {
        settle_withdrawal(state, withdrawal_id, true, None).await?;
    } else if bv.status == "failed" {
        let reason = bv
            .last_error
            .as_deref()
            .unwrap_or("the withdrawal failed in BaseVault");
        settle_withdrawal(state, withdrawal_id, false, Some(reason)).await?;
    }
    Ok(())
}

async fn settle_withdrawal(
    state: &AppState,
    withdrawal_id: &str,
    succeeded: bool,
    error_message: Option<&str>,
) -> Result<(), ApiError> {
    let now = Utc::now().to_rfc3339();
    let _write = state.write_lock.lock().await;
    let mut tx = state.db.begin().await.map_err(db_error)?;
    sqlx::query("UPDATE withdrawals SET status=?1,last_error=?2,updated_at=?3 WHERE id=?4")
        .bind(if succeeded { "completed" } else { "failed" })
        .bind(if succeeded {
            None
        } else {
            Some(error_message.unwrap_or("the withdrawal failed"))
        })
        .bind(&now)
        .bind(withdrawal_id)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    sqlx::query(
        "UPDATE ledger_entries SET status=?1,posted_at=CASE WHEN ?1='posted' THEN ?2 ELSE NULL END WHERE id=(SELECT ledger_entry_id FROM withdrawals WHERE id=?3)",
    )
    .bind(if succeeded { "posted" } else { "rejected" })
    .bind(&now)
    .bind(withdrawal_id)
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;
    sqlx::query(
        "UPDATE payment_operations SET status=?1,updated_at=?2 WHERE kind='withdrawal' AND resource_id=?3",
    )
    .bind(if succeeded { "completed" } else { "failed" })
    .bind(&now)
    .bind(withdrawal_id)
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    state.reserve_cache.lock().await.invalidate();
    Ok(())
}

async fn record_withdrawal_error(
    db: &SqlitePool,
    write_lock: &Mutex<()>,
    withdrawal_id: &str,
    message: &str,
) -> Result<(), ApiError> {
    let _write = write_lock.lock().await;
    sqlx::query("UPDATE withdrawals SET last_error=?1,updated_at=?2 WHERE id=?3")
        .bind(message)
        .bind(Utc::now().to_rfc3339())
        .bind(withdrawal_id)
        .execute(db)
        .await
        .map_err(db_error)?;
    Ok(())
}

fn spawn_withdrawal_watcher(state: AppState, withdrawal_id: String) {
    tokio::spawn(async move {
        for _ in 0..18 {
            time::sleep(Duration::from_secs(5)).await;
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM withdrawals WHERE id=?1")
                    .bind(&withdrawal_id)
                    .fetch_optional(&state.db)
                    .await
                    .ok()
                    .flatten();
            if matches!(status.as_deref(), Some("completed" | "failed") | None) {
                break;
            }
            if let Err(err) = sync_withdrawal_with_basevault(&state, &withdrawal_id).await {
                eprintln!(
                    "withdrawal refresh failed for {withdrawal_id}: {}",
                    err.message
                );
            }
        }
    });
}

fn start_withdrawal_refresher(state: AppState) {
    tokio::spawn(async move {
        let mut interval = time::interval(WITHDRAWAL_REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let pending_ids: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM withdrawals WHERE status IN ('awaiting_signer','submitted') AND basevault_rail IS NOT NULL ORDER BY created_at ASC LIMIT 25",
            )
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();
            for id in pending_ids {
                if let Err(err) = sync_withdrawal_with_basevault(&state, &id).await {
                    eprintln!(
                        "background withdrawal refresh failed for {id}: {}",
                        err.message
                    );
                }
            }
        }
    });
}

fn start_deposit_syncer(state: AppState) {
    tokio::spawn(async move {
        let mut interval = time::interval(DEPOSIT_SYNC_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let Ok(client) = load_basevault_client(&state.db).await else {
                continue;
            };
            let user_ids: Vec<String> = sqlx::query_scalar(
                "SELECT user_id FROM basevault_deposit_wallets ORDER BY updated_at DESC LIMIT 200",
            )
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();
            for user_id in user_ids {
                if let Err(err) = sync_user_deposits_with_basevault(&state, &client, &user_id).await
                {
                    eprintln!(
                        "background deposit sync failed for {user_id}: {}",
                        err.message
                    );
                }
            }
        }
    });
}

async fn read_basevault_config(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<BaseVaultConfigView>, ApiError> {
    require_root(&state, &headers).await?;
    Ok(Json(load_basevault_config_view(&state.db).await?))
}

async fn write_basevault_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<BaseVaultConfigInput>,
) -> Result<Json<BaseVaultConfigView>, ApiError> {
    require_root(&state, &headers).await?;
    let next_base_url = match input.base_url.as_deref() {
        Some(raw) => Some(basevault::validate_base_url(raw).map_err(ApiError::invalid)?),
        None => None,
    };
    let next_api_key = match input.api_key.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(char::is_control) {
                return Err(ApiError::invalid("api_key must be a non-empty secret"));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let effective_url = match next_base_url.as_ref() {
        Some(url) => Some(url.clone()),
        None => meta(&state.db, basevault::BASEVAULT_BASE_URL_KEY)
            .await
            .map_err(db_error)?,
    };
    let effective_key = match next_api_key.as_ref() {
        Some(key) => Some(key.clone()),
        None => meta(&state.db, basevault::BASEVAULT_API_KEY_KEY)
            .await
            .map_err(db_error)?,
    };
    if let (Some(base_url), Some(api_key)) = (effective_url, effective_key) {
        let client = basevault::BaseVaultClient::new(&basevault::Credentials { base_url, api_key })
            .map_err(basevault_error)?;
        let health = client.health().await.map_err(basevault_error)?;
        if !health.ok {
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "BaseVault health check returned ok=false",
            ));
        }
        client.relayer_status().await.map_err(basevault_error)?;
    }
    let _write = state.write_lock.lock().await;
    let mut tx = state.db.begin().await.map_err(db_error)?;
    if let Some(base_url) = next_base_url.as_deref() {
        set_meta_tx(&mut tx, basevault::BASEVAULT_BASE_URL_KEY, base_url).await?;
    }
    if let Some(api_key) = next_api_key.as_deref() {
        set_meta_tx(&mut tx, basevault::BASEVAULT_API_KEY_KEY, api_key).await?;
    }
    tx.commit().await.map_err(db_error)?;
    state.reserve_cache.lock().await.invalidate();
    Ok(Json(load_basevault_config_view(&state.db).await?))
}

async fn read_basevault_reserve(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AdminBaseVaultReserveView>, ApiError> {
    require_root(&state, &headers).await?;
    let balances = load_admin_balances(&state.db).await?;
    let total_liabilities = balances.summary.total_available_usd_nanos;
    let base_url = meta(&state.db, basevault::BASEVAULT_BASE_URL_KEY)
        .await
        .map_err(db_error)?;
    let client = match load_basevault_client(&state.db).await {
        Ok(client) => client,
        Err(basevault::BaseVaultError::NotConfigured) => {
            return Ok(Json(AdminBaseVaultReserveView {
                configured: false,
                base_url,
                midas_total_liabilities_usd_nanos: total_liabilities,
                midas_total_liabilities_usd: format_usd(total_liabilities),
                reserve: None,
                relayer: None,
                error: None,
            }));
        }
        Err(err) => {
            return Ok(Json(AdminBaseVaultReserveView {
                configured: true,
                base_url,
                midas_total_liabilities_usd_nanos: total_liabilities,
                midas_total_liabilities_usd: format_usd(total_liabilities),
                reserve: None,
                relayer: None,
                error: Some(err.message()),
            }));
        }
    };
    let (reserve_res, relayer_res) = tokio::join!(client.reserve(), client.relayer_status());
    let mut errors = Vec::new();
    let reserve = match reserve_res {
        Ok(res) => {
            state
                .reserve_cache
                .lock()
                .await
                .set(client.base_url().to_string(), res.clone());
            Some(res)
        }
        Err(err) => {
            errors.push(err.message());
            None
        }
    };
    let relayer = match relayer_res {
        Ok(res) => Some(res),
        Err(err) => {
            errors.push(err.message());
            None
        }
    };
    Ok(Json(AdminBaseVaultReserveView {
        configured: true,
        base_url: Some(client.base_url().to_string()),
        midas_total_liabilities_usd_nanos: total_liabilities,
        midas_total_liabilities_usd: format_usd(total_liabilities),
        reserve,
        relayer,
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join(" · "))
        },
    }))
}

async fn trigger_basevault_tick(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_root(&state, &headers).await?;
    let client = load_basevault_client(&state.db)
        .await
        .map_err(basevault_error)?;
    let result = client.relayer_tick().await.map_err(basevault_error)?;
    state.reserve_cache.lock().await.invalidate();
    Ok(Json(result))
}

async fn trigger_basevault_rebalance(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_root(&state, &headers).await?;
    let client = load_basevault_client(&state.db)
        .await
        .map_err(basevault_error)?;
    let result = client.rebalance_treasury().await.map_err(basevault_error)?;
    state.reserve_cache.lock().await.invalidate();
    Ok(Json(result))
}

async fn list_admin_withdrawals(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AdminWithdrawal>>, ApiError> {
    require_root(&state, &headers).await?;
    let rows = sqlx::query(
        "SELECT w.id,w.user_id,w.destination_address,a.symbol,n.chain_id,n.name,w.amount_usd_nanos,w.transaction_hash,w.status,w.basevault_rail,w.basevault_status,w.cctp_dest_tx_hash,w.cctp_forward_state,w.cctp_estimated_fee_usdc_raw,w.cctp_estimated_receive_usdc_raw,w.last_error,w.created_at FROM withdrawals w JOIN supported_assets a ON a.id=w.asset_id JOIN evm_networks n ON n.chain_id=a.chain_id ORDER BY w.created_at DESC,w.id DESC LIMIT 100",
    )
    .fetch_all(&state.db)
    .await
    .map_err(db_error)?;
    Ok(Json(
        rows.into_iter()
            .map(|row| {
                let amount_usd_nanos: i64 = row.get(6);
                let status: String = row.get(8);
                let basevault_rail: Option<String> = row.get(9);
                let retryable = basevault_rail.is_some()
                    && matches!(status.as_str(), "awaiting_signer" | "submitted");
                AdminWithdrawal {
                    id: row.get(0),
                    user_id: row.get(1),
                    destination_address: row.get(2),
                    asset_symbol: row.get(3),
                    chain_id: row.get(4),
                    network_name: row.get(5),
                    amount_usd_nanos,
                    amount_usd: format_usd(amount_usd_nanos),
                    transaction_hash: row.get(7),
                    status,
                    basevault_rail,
                    basevault_status: row.get(10),
                    cctp_dest_tx_hash: row.get(11),
                    cctp_forward_state: row.get(12),
                    cctp_estimated_fee_usdc_raw: row.get(13),
                    cctp_estimated_receive_usdc_raw: row.get(14),
                    last_error: row.get(15),
                    created_at: row.get(16),
                    retryable,
                }
            })
            .collect(),
    ))
}

async fn retry_withdrawal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<WithdrawalResponse>, ApiError> {
    require_root(&state, &headers).await?;
    sync_withdrawal_with_basevault(&state, &id).await?;
    Ok(Json(read_withdrawal_response(&state.db, &id).await?))
}

async fn read_withdrawal_response(
    db: &SqlitePool,
    id: &str,
) -> Result<WithdrawalResponse, ApiError> {
    let row = sqlx::query(
        "SELECT w.id,a.symbol,w.destination_address,w.address_book_entry_id,b.label,w.amount_usd_nanos,w.transaction_hash,w.status,w.basevault_rail,w.basevault_status,w.cctp_dest_tx_hash,w.cctp_forward_state,w.cctp_estimated_fee_usdc_raw,w.cctp_estimated_receive_usdc_raw FROM withdrawals w JOIN supported_assets a ON a.id=w.asset_id LEFT JOIN address_book_entries b ON b.id=w.address_book_entry_id WHERE w.id=?1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(db_error)?
    .ok_or_else(|| ApiError::invalid("withdrawal does not exist"))?;
    let amount_usd_nanos: i64 = row.get(5);
    Ok(WithdrawalResponse {
        id: row.get(0),
        asset_symbol: row.get(1),
        destination_address: row.get(2),
        address_book_entry_id: row.get(3),
        destination_label: row.get(4),
        amount_usd_nanos,
        amount_usd: format_usd(amount_usd_nanos),
        transaction_hash: row.get(6),
        status: row.get(7),
        basevault_rail: row.get(8),
        basevault_status: row.get(9),
        cctp_dest_tx_hash: row.get(10),
        cctp_forward_state: row.get(11),
        cctp_estimated_fee_usdc_raw: row.get(12),
        cctp_estimated_receive_usdc_raw: row.get(13),
    })
}

async fn load_basevault_config_view(db: &SqlitePool) -> Result<BaseVaultConfigView, ApiError> {
    Ok(BaseVaultConfigView {
        base_url: meta(db, basevault::BASEVAULT_BASE_URL_KEY)
            .await
            .map_err(db_error)?,
        api_key_configured: meta(db, basevault::BASEVAULT_API_KEY_KEY)
            .await
            .map_err(db_error)?
            .is_some(),
    })
}

async fn load_basevault_client(
    db: &SqlitePool,
) -> Result<basevault::BaseVaultClient, basevault::BaseVaultError> {
    let base_url = meta(db, basevault::BASEVAULT_BASE_URL_KEY)
        .await
        .map_err(|err| basevault::BaseVaultError::Unavailable(err.to_string()))?;
    let api_key = meta(db, basevault::BASEVAULT_API_KEY_KEY)
        .await
        .map_err(|err| basevault::BaseVaultError::Unavailable(err.to_string()))?;
    let (Some(base_url), Some(api_key)) = (base_url, api_key) else {
        return Err(basevault::BaseVaultError::NotConfigured);
    };
    basevault::BaseVaultClient::new(&basevault::Credentials { base_url, api_key })
}

fn basevault_error(err: basevault::BaseVaultError) -> ApiError {
    match err {
        basevault::BaseVaultError::NotConfigured => ApiError::conflict("not_configured"),
        basevault::BaseVaultError::Rejected {
            status,
            code,
            message,
        } => {
            let mapped = StatusCode::from_u16(status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
            ApiError::new(mapped, format!("{code}: {message}"))
        }
        basevault::BaseVaultError::Unavailable(message) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!("BaseVault error: {message}"),
        ),
    }
}

fn builtin_network(chain_id: i64) -> Option<BuiltinEvmNetwork> {
    BUILTIN_EVM_NETWORKS
        .into_iter()
        .find(|network| network.chain_id == chain_id)
}

fn builtin_asset(id: &str) -> Option<BuiltinAsset> {
    BUILTIN_ASSETS.into_iter().find(|asset| asset.id == id)
}

fn builtin_assets_with_rails(live: Option<&basevault::RailsResponse>) -> Vec<SupportedAsset> {
    let live_deposit_rails: Option<HashSet<&str>> = live.map(|rails| {
        rails
            .deposit_rails
            .iter()
            .map(|r| r.rail.as_str())
            .collect()
    });
    let live_withdrawal_rails: Option<HashSet<&str>> = live.map(|rails| {
        rails
            .withdrawal_rails
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.rail.as_str())
            .collect()
    });
    BUILTIN_ASSETS
        .into_iter()
        .filter(|asset| asset.rail.is_some())
        .map(|asset| {
            let rail = asset.rail.expect("filtered asset has rail");
            let deposit_enabled = match &live_deposit_rails {
                Some(set) => set.contains(rail),
                None => asset.default_deposit_enabled,
            };
            let withdrawal_enabled = match &live_withdrawal_rails {
                Some(set) => set.contains(rail),
                None => asset.default_withdrawal_enabled,
            };
            SupportedAsset {
                id: asset.id.to_string(),
                chain_id: asset.chain_id,
                symbol: asset.symbol.to_string(),
                contract_address: asset.contract_address.to_string(),
                token_decimals: asset.token_decimals,
                enabled: deposit_enabled || withdrawal_enabled,
                deposit_enabled,
                withdrawal_enabled,
                rail: Some(rail.to_string()),
                network_name: builtin_network(asset.chain_id)
                    .map(|network| network.name.to_string()),
            }
        })
        .collect()
}

fn keccak256(bytes: &[u8]) -> [u8; 32] {
    let mut output = [0u8; 32];
    let mut hasher = Keccak::v256();
    hasher.update(bytes);
    hasher.finalize(&mut output);
    output
}

fn parse_evm_address(value: &str, name: &str) -> Result<String, ApiError> {
    let trimmed = value.trim();
    let hex_part = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .ok_or_else(|| ApiError::invalid(format!("{name} must be a valid EVM address")))?;
    if hex_part.len() != 40 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::invalid(format!(
            "{name} must be a valid EVM address"
        )));
    }
    Ok(format!("0x{}", hex_part.to_ascii_lowercase()))
}

async fn table_exists(db: &SqlitePool, table: &str) -> anyhow::Result<bool> {
    let exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
    )
    .bind(table)
    .fetch_one(db)
    .await?;
    Ok(exists != 0)
}

async fn migrate(db: &SqlitePool) -> anyhow::Result<()> {
    for statement in include_str!("../sql/schema.sql")
        .split(";\n")
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
    {
        sqlx::query(statement).execute(db).await?;
    }
    if !table_has_column(db, "users", "kind").await? {
        sqlx::query("ALTER TABLE users ADD COLUMN kind TEXT NOT NULL DEFAULT 'human' CHECK (kind IN ('human','fund'))")
            .execute(db)
            .await?;
    }
    if !table_has_column(db, "users", "name").await? {
        sqlx::query("ALTER TABLE users ADD COLUMN name TEXT")
            .execute(db)
            .await?;
    }
    if !table_has_column(db, "users", "manager_user_id").await? {
        sqlx::query("ALTER TABLE users ADD COLUMN manager_user_id TEXT")
            .execute(db)
            .await?;
    }
    if !table_has_column(db, "users", "status").await? {
        sqlx::query("ALTER TABLE users ADD COLUMN status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','disabled'))")
            .execute(db)
            .await?;
    }
    sqlx::query("CREATE INDEX IF NOT EXISTS users_kind_created_idx ON users(kind, created_at DESC, id DESC)")
        .execute(db)
        .await?;
    remove_fund_user_wallet_keys(db).await?;
    rebuild_adjustments_without_operator_foreign_key(db).await?;
    if !table_has_column(db, "supported_assets", "token_decimals").await? {
        sqlx::query(
            "ALTER TABLE supported_assets ADD COLUMN token_decimals INTEGER NOT NULL DEFAULT 6",
        )
        .execute(db)
        .await?;
    }
    if !table_has_column(db, "withdrawals", "address_book_entry_id").await? {
        sqlx::query(
            "ALTER TABLE withdrawals ADD COLUMN address_book_entry_id TEXT REFERENCES address_book_entries(id)",
        )
        .execute(db)
        .await?;
    }
    for (column, ddl) in [
        ("gas_reservation_wei", "TEXT"),
        ("signed_transaction", "TEXT"),
        ("last_error", "TEXT"),
        ("basevault_rail", "TEXT"),
        ("basevault_status", "TEXT"),
        ("cctp_dest_tx_hash", "TEXT"),
        ("cctp_forward_state", "TEXT"),
        ("cctp_estimated_fee_usdc_raw", "INTEGER"),
        ("cctp_estimated_receive_usdc_raw", "INTEGER"),
        ("basevault_voucher_json", "TEXT"),
    ] {
        if !table_has_column(db, "withdrawals", column).await? {
            sqlx::query(&format!(
                "ALTER TABLE withdrawals ADD COLUMN {column} {ddl}"
            ))
            .execute(db)
            .await?;
        }
    }
    migrate_usd_ledger_to_nanodollars(db).await?;
    migrate_ledger_running_balances(db).await?;
    sqlx::query("DELETE FROM app_meta WHERE key='etherscan_api_key'")
        .execute(db)
        .await?;
    seed_builtin_evm(db).await?;
    Ok(())
}

async fn seed_builtin_evm(db: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query("UPDATE supported_assets SET enabled=0")
        .execute(db)
        .await?;
    sqlx::query("UPDATE evm_networks SET enabled=0")
        .execute(db)
        .await?;
    for network in BUILTIN_EVM_NETWORKS {
        sqlx::query(
            "INSERT INTO evm_networks(chain_id,name,rpc_url,enabled) VALUES(?1,?2,?3,?4) ON CONFLICT(chain_id) DO UPDATE SET name=excluded.name,rpc_url=excluded.rpc_url,enabled=excluded.enabled",
        )
        .bind(network.chain_id)
        .bind(network.name)
        .bind(network.rpc_url)
        .bind(if network.enabled { 1_i64 } else { 0_i64 })
        .execute(db)
        .await?;
    }
    for asset in BUILTIN_ASSETS {
        let enabled = asset.default_deposit_enabled || asset.default_withdrawal_enabled;
        sqlx::query(
            "INSERT INTO supported_assets(id,chain_id,symbol,contract_address,token_decimals,enabled) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(id) DO UPDATE SET chain_id=excluded.chain_id,symbol=excluded.symbol,contract_address=excluded.contract_address,token_decimals=excluded.token_decimals,enabled=excluded.enabled",
        )
        .bind(asset.id)
        .bind(asset.chain_id)
        .bind(asset.symbol)
        .bind(asset.contract_address)
        .bind(asset.token_decimals as i64)
        .bind(if enabled { 1_i64 } else { 0_i64 })
        .execute(db)
        .await?;
    }
    Ok(())
}

fn data_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from("/var/lib/midas")
    }
    #[cfg(not(target_os = "linux"))]
    {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("midas")
    }
}

fn address_book_label(value: &str) -> Result<String, ApiError> {
    let label = value.trim();
    if label.is_empty() || label.chars().count() > 80 || label.chars().any(char::is_control) {
        return Err(ApiError::invalid(
            "address book label must contain 1 to 80 visible characters",
        ));
    }
    Ok(label.to_string())
}

async fn read_address_book_entry(
    db: &SqlitePool,
    user_id: &str,
    id: &str,
) -> Result<AddressBookEntry, ApiError> {
    let row = sqlx::query("SELECT id,chain_id,label,address,created_at,updated_at FROM address_book_entries WHERE id=?1 AND user_id=?2")
        .bind(id)
        .bind(user_id)
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| ApiError::invalid("address book entry does not exist"))?;
    address_book_entry(row)
}

fn address_book_entry(row: sqlx::sqlite::SqliteRow) -> Result<AddressBookEntry, ApiError> {
    let chain_id: i64 = row.get(1);
    let network = builtin_network(chain_id)
        .ok_or_else(|| ApiError::invalid("address book entry uses an unsupported EVM network"))?;
    Ok(AddressBookEntry {
        id: row.get(0),
        chain_id,
        chain_name: network.name.to_string(),
        label: row.get(2),
        address: row.get(3),
        created_at: row.get(4),
        updated_at: row.get(5),
    })
}

/// The user's running ledger chain: the grand total of every balance delta
/// ever inserted for the user, read from the latest entry's post balance.
/// Only a tail that predates the running-balance columns (legacy or manually
/// inserted rows) falls back to a full-history sum.
const LEDGER_CHAIN_BALANCE_SQL: &str = "SELECT COALESCE((SELECT post_balance_usd_nanos FROM ledger_entries WHERE user_id=?1 ORDER BY rowid DESC LIMIT 1),(SELECT COALESCE(SUM(balance_delta_usd_nanos),0) FROM ledger_entries WHERE user_id=?1))";

async fn ledger_chain_balance(
    db: &mut sqlx::SqliteConnection,
    user_id: &str,
) -> Result<i64, ApiError> {
    sqlx::query_scalar(LEDGER_CHAIN_BALANCE_SQL)
        .bind(user_id)
        .fetch_one(&mut *db)
        .await
        .map_err(db_error)
}

async fn available_balance(db: &SqlitePool, user_id: &str) -> Result<i64, ApiError> {
    // The chain tail already counts every inserted delta, including reserved
    // withdrawals; entries that were later released (rejected or disabled)
    // subtract themselves back out without rewriting the chain. Both lookups
    // are index searches, so the balance no longer scales with history.
    sqlx::query_scalar("SELECT COALESCE((SELECT post_balance_usd_nanos FROM ledger_entries WHERE user_id=?1 ORDER BY rowid DESC LIMIT 1),(SELECT COALESCE(SUM(balance_delta_usd_nanos),0) FROM ledger_entries WHERE user_id=?1)) - COALESCE((SELECT SUM(balance_delta_usd_nanos) FROM ledger_entries WHERE user_id=?1 AND status IN ('rejected','disabled')),0)")
        .bind(user_id)
        .fetch_one(db)
        .await
        .map_err(db_error)
}

async fn insert_ledger(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    entry: LedgerInsert<'_>,
) -> Result<(), ApiError> {
    let pre_balance_usd_nanos = ledger_chain_balance(tx, entry.user_id).await?;
    let post_balance_usd_nanos = pre_balance_usd_nanos
        .checked_add(entry.balance_delta_usd_nanos)
        .ok_or_else(|| ApiError::invalid("the ledger balance would exceed the supported range"))?;
    sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,asset_id,amount_usd_nanos,balance_delta_usd_nanos,pre_balance_usd_nanos,post_balance_usd_nanos,counterparty_user_id,external_reference,note,created_at,posted_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,CASE WHEN ?4='posted' THEN ?13 ELSE NULL END)")
        .bind(entry.id)
        .bind(entry.user_id)
        .bind(entry.kind)
        .bind(entry.status)
        .bind(entry.asset_id)
        .bind(entry.amount_usd_nanos)
        .bind(entry.balance_delta_usd_nanos)
        .bind(pre_balance_usd_nanos)
        .bind(post_balance_usd_nanos)
        .bind(entry.counterparty_user_id)
        .bind(entry.external_reference)
        .bind(entry.note)
        .bind(entry.now)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

async fn insert_operation(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    operation: OperationInsert<'_>,
) -> Result<(), ApiError> {
    sqlx::query("INSERT INTO payment_operations(id,user_id,kind,idempotency_key,resource_id,status,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7)")
        .bind(operation.id)
        .bind(operation.user_id)
        .bind(operation.kind)
        .bind(operation.idempotency_key)
        .bind(operation.resource_id)
        .bind(operation.status)
        .bind(operation.now)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

async fn operation_resource(
    db: &SqlitePool,
    user_id: &str,
    kind: &str,
    idempotency_key: &str,
) -> Result<Option<String>, ApiError> {
    sqlx::query_scalar("SELECT resource_id FROM payment_operations WHERE user_id=?1 AND kind=?2 AND idempotency_key=?3")
        .bind(user_id)
        .bind(kind)
        .bind(idempotency_key)
        .fetch_optional(db)
        .await
        .map_err(db_error)
        .map(|value| value.flatten())
}

fn idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let value = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 128)
        .ok_or_else(|| {
            ApiError::invalid(
                "Idempotency-Key is required for payment writes and must be at most 128 characters",
            )
        })?;
    Ok(value.to_string())
}

async fn require_internal_user(state: &AppState, headers: &HeaderMap) -> Result<String, ApiError> {
    if headers.contains_key("x-api-key") {
        return require_fund_user_api_key(state, fund_user_api_key(headers)?).await;
    }
    require_initialized_user(state, headers).await
}

async fn require_fund_user_api_key(state: &AppState, api_key: &str) -> Result<String, ApiError> {
    if meta(&state.db, ROOT_USER_ID_KEY)
        .await
        .map_err(db_error)?
        .is_none()
    {
        return Err(ApiError::not_configured());
    }
    fund_user_id_for_api_key(&state.db, api_key).await
}

async fn fund_user_id_for_api_key(db: &SqlitePool, api_key: &str) -> Result<String, ApiError> {
    sqlx::query_scalar("SELECT u.id FROM fund_user_api_keys k JOIN users u ON u.id=k.user_id WHERE k.api_key_hash=?1 AND u.kind='fund' AND u.status='active'")
        .bind(fund_user_api_key_hash(api_key))
        .fetch_optional(db)
        .await
        .map_err(db_error)?
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "a valid fund API key is required"))
}

async fn require_user(state: &AppState, headers: &HeaderMap) -> Result<String, ApiError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(ApiError::unauthorized)?;
    let principal = state
        .verifier
        .verify(token)
        .await
        .map_err(|_| ApiError::unauthorized())?;
    Uuid::parse_str(&principal.subject).map_err(|_| ApiError::unauthorized())?;
    sqlx::query("INSERT OR IGNORE INTO users(id) VALUES(?1)")
        .bind(&principal.subject)
        .execute(&state.db)
        .await
        .map_err(db_error)?;
    Ok(principal.subject)
}

async fn require_initialized_user(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<String, ApiError> {
    if meta(&state.db, ROOT_USER_ID_KEY)
        .await
        .map_err(db_error)?
        .is_none()
    {
        return Err(ApiError::not_configured());
    }
    let user_id = require_user(state, headers).await?;
    Ok(user_id)
}

async fn require_root(state: &AppState, headers: &HeaderMap) -> Result<String, ApiError> {
    let user = require_initialized_user(state, headers).await?;
    if meta(&state.db, ROOT_USER_ID_KEY)
        .await
        .map_err(db_error)?
        .as_deref()
        != Some(&user)
    {
        return Err(ApiError::forbidden());
    }
    Ok(user)
}

async fn meta(db: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM app_meta WHERE key=?1")
        .bind(key)
        .fetch_optional(db)
        .await
}

async fn set_meta(db: &SqlitePool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO app_meta(key,value,updated_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at")
        .bind(key)
        .bind(value)
        .bind(Utc::now().to_rfc3339())
        .execute(db)
        .await?;
    Ok(())
}

async fn set_meta_tx(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    key: &str,
    value: &str,
) -> Result<(), ApiError> {
    sqlx::query("INSERT INTO app_meta(key,value,updated_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at")
        .bind(key)
        .bind(value)
        .bind(Utc::now().to_rfc3339())
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

fn db_error(_: sqlx::Error) -> ApiError {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "database operation failed",
    )
}

fn format_usd(nanos: i64) -> String {
    let sign = if nanos < 0 { "-" } else { "" };
    let absolute = nanos.unsigned_abs();
    format!(
        "{sign}{}.{:09}",
        absolute / 1_000_000_000,
        absolute % 1_000_000_000
    )
}

async fn open_db(path: &PathBuf) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .foreign_keys(true);
    Ok(SqlitePool::connect_with(options).await?)
}

async fn rebuild_adjustments_without_operator_foreign_key(db: &SqlitePool) -> anyhow::Result<()> {
    let foreign_keys = sqlx::query("PRAGMA foreign_key_list(adjustments)")
        .fetch_all(db)
        .await?;
    if !foreign_keys
        .iter()
        .any(|row| row.get::<String, _>(3) == "operator_user_id")
    {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    sqlx::query("CREATE TABLE adjustments_rebuilt (id TEXT PRIMARY KEY,user_id TEXT NOT NULL REFERENCES users(id),operator_user_id TEXT NOT NULL,ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO adjustments_rebuilt(id,user_id,operator_user_id,ledger_entry_id,created_at) SELECT id,user_id,operator_user_id,ledger_entry_id,created_at FROM adjustments")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DROP TABLE adjustments")
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE adjustments_rebuilt RENAME TO adjustments")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn remove_fund_user_wallet_keys(db: &SqlitePool) -> anyhow::Result<()> {
    let fund_wallets =
        "SELECT w.id FROM wallet_addresses w JOIN users u ON u.id=w.user_id WHERE u.kind='fund'";
    let has_cursors = table_exists(db, "deposit_discovery_cursors").await?;
    let has_snapshots = table_exists(db, "wallet_asset_snapshots").await?;
    let mut tx = db.begin().await?;
    if has_cursors {
        sqlx::query(&format!(
            "DELETE FROM deposit_discovery_cursors WHERE wallet_address_id IN ({fund_wallets})"
        ))
        .execute(&mut *tx)
        .await?;
    }
    if has_snapshots {
        sqlx::query(&format!(
            "DELETE FROM wallet_asset_snapshots WHERE wallet_address_id IN ({fund_wallets})"
        ))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(&format!(
        "DELETE FROM wallet_private_keys WHERE wallet_address_id IN ({fund_wallets})"
    ))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn table_has_column(db: &SqlitePool, table: &str, column: &str) -> anyhow::Result<bool> {
    let rows = sqlx::query(&format!("PRAGMA table_info({table})"))
        .fetch_all(db)
        .await?;
    Ok(rows
        .iter()
        .any(|row| row.get::<String, _>("name") == column))
}

async fn migrate_usd_ledger_to_nanodollars(db: &SqlitePool) -> anyhow::Result<()> {
    let unit_marker = meta(db, USD_LEDGER_UNIT_KEY).await?;
    if unit_marker.as_deref() == Some(USD_LEDGER_UNIT_NANODOLLARS) {
        return Ok(());
    }
    if let Some(unit_marker) = unit_marker {
        anyhow::bail!("unsupported USD ledger unit marker: {unit_marker}");
    }

    let mut legacy_column_count = 0;
    let mut nanos_column_count = 0;
    for (table, legacy_column, nanos_column) in USD_LEDGER_COLUMNS {
        legacy_column_count += table_has_column(db, table, legacy_column).await? as usize;
        nanos_column_count += table_has_column(db, table, nanos_column).await? as usize;
    }
    if legacy_column_count != 0 && nanos_column_count != 0 {
        anyhow::bail!("USD ledger schema mixes micro-dollar and nanodollar columns");
    }
    if legacy_column_count != 0 && legacy_column_count != USD_LEDGER_COLUMNS.len() {
        anyhow::bail!("USD ledger schema is missing one or more micro-dollar columns");
    }
    if nanos_column_count != 0 && nanos_column_count != USD_LEDGER_COLUMNS.len() {
        anyhow::bail!("USD ledger schema is missing one or more nanodollar columns");
    }
    if legacy_column_count == 0 && nanos_column_count == 0 {
        anyhow::bail!("USD ledger schema has no recognized amount columns");
    }

    let mut tx = db.begin().await?;
    if legacy_column_count == USD_LEDGER_COLUMNS.len() {
        for (table, legacy_column, nanos_column) in USD_LEDGER_COLUMNS {
            sqlx::query(&format!(
                "ALTER TABLE {table} RENAME COLUMN {legacy_column} TO {nanos_column}"
            ))
            .execute(&mut *tx)
            .await?;
        }
        for (table, _, nanos_column) in USD_LEDGER_COLUMNS {
            let overflowing_rows: i64 = sqlx::query_scalar(&format!(
                "SELECT COUNT(*) FROM {table} WHERE {nanos_column}>?1 OR {nanos_column}<?2"
            ))
            .bind(MAX_LEGACY_MICROS_FOR_NANO_MIGRATION)
            .bind(MIN_LEGACY_MICROS_FOR_NANO_MIGRATION)
            .fetch_one(&mut *tx)
            .await?;
            if overflowing_rows != 0 {
                anyhow::bail!(
                    "cannot migrate {table}.{nanos_column}: multiplying a legacy micro-dollar value would overflow i64"
                );
            }
            sqlx::query(&format!(
                "UPDATE {table} SET {nanos_column}={nanos_column}*{USD_NANOS_PER_MICRO}"
            ))
            .execute(&mut *tx)
            .await?;
        }
    }
    sqlx::query("INSERT INTO app_meta(key,value,updated_at) VALUES(?1,?2,?3)")
        .bind(USD_LEDGER_UNIT_KEY)
        .bind(USD_LEDGER_UNIT_NANODOLLARS)
        .bind(Utc::now().to_rfc3339())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Backfills the running pre/post balance chain for every existing ledger
/// entry, then relaxes nothing: new entries always carry both values. Runs
/// once, atomically, when the columns are first added.
async fn migrate_ledger_running_balances(db: &SqlitePool) -> anyhow::Result<()> {
    if !table_has_column(db, "ledger_entries", "pre_balance_usd_nanos").await? {
        let mut tx = db.begin().await?;
        sqlx::query("ALTER TABLE ledger_entries ADD COLUMN pre_balance_usd_nanos INTEGER")
            .execute(&mut *tx)
            .await?;
        sqlx::query("ALTER TABLE ledger_entries ADD COLUMN post_balance_usd_nanos INTEGER")
            .execute(&mut *tx)
            .await?;
        let user_ids: Vec<String> = sqlx::query_scalar("SELECT id FROM users")
            .fetch_all(&mut *tx)
            .await?;
        for user_id in user_ids {
            let rows = sqlx::query(
                "SELECT id,balance_delta_usd_nanos FROM ledger_entries WHERE user_id=?1 ORDER BY rowid",
            )
            .bind(&user_id)
            .fetch_all(&mut *tx)
            .await?;
            let mut running: i64 = 0;
            for row in rows {
                let id: String = row.get(0);
                let delta: i64 = row.get(1);
                let pre = running;
                running = running
                    .checked_add(delta)
                    .context("ledger balance overflow during running-balance backfill")?;
                sqlx::query("UPDATE ledger_entries SET pre_balance_usd_nanos=?1,post_balance_usd_nanos=?2 WHERE id=?3")
                    .bind(pre)
                    .bind(running)
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
    }
    if !table_has_column(db, "payment_agreement_charges", "batch_id").await? {
        sqlx::query("ALTER TABLE payment_agreement_charges ADD COLUMN batch_id TEXT REFERENCES payment_agreement_charge_batches(id)")
            .execute(db)
            .await?;
    }
    sqlx::query("CREATE INDEX IF NOT EXISTS payment_agreement_charges_batch_idx ON payment_agreement_charges(batch_id)")
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct MockBaseVaultState {
        api_key: String,
        deposit_address: String,
        cumulative_base_raw: Arc<Mutex<i64>>,
        cumulative_arb_raw: Arc<Mutex<i64>>,
        vault_usdc_raw: Arc<Mutex<i64>>,
        withdraw_fail_mode: Arc<Mutex<Option<String>>>,
        withdrawal_status: Arc<Mutex<HashMap<String, basevault::BaseVaultWithdrawal>>>,
        create_calls: Arc<AtomicUsize>,
        refresh_calls: Arc<AtomicUsize>,
    }

    async fn spawn_mock_basevault(
        mock: MockBaseVaultState,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route(
                "/api/v1/health",
                get(|| async {
                    Json(serde_json::json!({
                        "ok": true,
                        "enabled": true,
                        "chain_id": 8453,
                        "withdraw_signing_enabled": true,
                        "relay_enabled": true,
                        "cctp_enabled": true,
                        "hot_cold_cap_enabled": true
                    }))
                }),
            )
            .route(
                "/api/v1/rails",
                get(|| async {
                    Json(serde_json::json!({
                        "deposit_rails": [
                            { "rail": "base-usdc", "name": "Base", "short_name": "Base", "chain_id": 8453, "cctp_domain": 6, "usdc_address": "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913", "explorer_url": "https://basescan.org", "is_base": true },
                            { "rail": "arb-usdc", "name": "Arbitrum One", "short_name": "Arbitrum", "chain_id": 42161, "cctp_domain": 3, "usdc_address": "0xaf88d065e77c8cc2239327c5edb3a432268e5831", "explorer_url": "https://arbiscan.io", "is_base": false },
                            { "rail": "op-usdc", "name": "OP Mainnet", "short_name": "OP", "chain_id": 10, "cctp_domain": 2, "usdc_address": "0x0b2c639c533813f4aa9d7837caf62653d097ff85", "explorer_url": "https://optimistic.etherscan.io", "is_base": false },
                            { "rail": "polygon-usdc", "name": "Polygon PoS", "short_name": "Polygon", "chain_id": 137, "cctp_domain": 7, "usdc_address": "0x3c499c542cef5e3811e1192ce70d8cc03d5c3359", "explorer_url": "https://polygonscan.com", "is_base": false }
                        ],
                        "withdrawal_rails": [
                            { "rail": "base-usdc", "name": "Base", "short_name": "Base", "chain_id": 8453, "cctp_domain": 6, "usdc_address": "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913", "explorer_url": "https://basescan.org", "is_cctp": false, "enabled": true, "estimated_seconds": 4 },
                            { "rail": "arb-usdc", "name": "Arbitrum One", "short_name": "Arbitrum", "chain_id": 42161, "cctp_domain": 3, "usdc_address": "0xaf88d065e77c8cc2239327c5edb3a432268e5831", "explorer_url": "https://arbiscan.io", "is_cctp": true, "enabled": true, "estimated_seconds": 20 }
                        ]
                    }))
                }),
            )
            .route(
                "/api/v1/reserve",
                get(|State(mock): State<MockBaseVaultState>| async move {
                    let vault_usdc = *mock.vault_usdc_raw.lock().await;
                    Json(serde_json::json!({
                        "enabled": true,
                        "chain_id": 8453,
                        "usdc_address": "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913",
                        "vault_address": "0x1111111111111111111111111111111111111111",
                        "deposit_router_address": "0x2222222222222222222222222222222222222222",
                        "signer_address": "0x3333333333333333333333333333333333333333",
                        "authority_address": "0x4444444444444444444444444444444444444444",
                        "explorer_url": "https://basescan.org",
                        "withdraw_signing_enabled": true,
                        "relay_enabled": true,
                        "cctp_enabled": true,
                        "hot_cold_cap_enabled": true,
                        "cold_treasury_address": "0x5555555555555555555555555555555555555555",
                        "hot_float_max_raw": 2000000000,
                        "hot_float_target_raw": 1000000000,
                        "deposit_rails": [
                            { "rail": "base-usdc", "name": "Base", "short_name": "Base", "chain_id": 8453, "cctp_domain": 6, "usdc_address": "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913", "explorer_url": "https://basescan.org", "is_base": true }
                        ],
                        "withdrawal_rails": [
                            { "rail": "base-usdc", "name": "Base", "short_name": "Base", "chain_id": 8453, "cctp_domain": 6, "usdc_address": "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913", "explorer_url": "https://basescan.org", "is_cctp": false, "enabled": true, "estimated_seconds": 4 },
                            { "rail": "arb-usdc", "name": "Arbitrum One", "short_name": "Arbitrum", "chain_id": 42161, "cctp_domain": 3, "usdc_address": "0xaf88d065e77c8cc2239327c5edb3a432268e5831", "explorer_url": "https://arbiscan.io", "is_cctp": true, "enabled": true, "estimated_seconds": 20 }
                        ],
                        "reserve": {
                            "total_observed_deposits_raw": vault_usdc,
                            "total_issued_withdrawals_raw": 0,
                            "total_rebalanced_to_cold_raw": 0,
                            "expected_onchain_usdc_raw": vault_usdc,
                            "total_unswept_usdc_raw": 0,
                            "base_unswept_usdc_raw": 0,
                            "in_flight_cctp_usdc_raw": 0,
                            "tracked_slot_rails": 1,
                            "withdrawal_counts": { "pending": 0, "submitted": 0, "confirmed": 0, "self_claim": 0, "failed": 0 }
                        },
                        "onchain": {
                            "vault_usdc_raw": vault_usdc.to_string(),
                            "cold_usdc_raw": "5000000000",
                            "hot_exposure_raw": vault_usdc.to_string(),
                            "total_onchain_usdc_raw": (vault_usdc + 5_000_000_000).to_string(),
                            "delta_vs_expected_raw": "0",
                            "signer_address": "0x3333333333333333333333333333333333333333",
                            "authority_address": "0x4444444444444444444444444444444444444444",
                            "checked_at": 1700000000
                        },
                        "recent_cctp_sweeps": []
                    }))
                }),
            )
            .route(
                "/api/v1/cctp/quote",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    let rail = params.get("rail").cloned().unwrap_or_default();
                    let amount: i64 = params
                        .get("amount_usdc_raw")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let fee = 250_000_i64;
                    if amount < fee + 100_000 {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "error": { "code": "amount_too_small", "message": "Amount too small for CCTP fee" }
                            })),
                        )
                            .into_response();
                    }
                    Json(serde_json::json!({
                        "rail": rail,
                        "destination_domain": 3,
                        "amount_usdc_raw": amount,
                        "protocol_fee_bps": 1.3,
                        "protocol_fee_usdc_raw": 10_000,
                        "forward_fee_usdc_raw": 240_000,
                        "estimated_cctp_fee_usdc_raw": fee,
                        "max_fee_usdc_raw": 300_000,
                        "min_finality_threshold": 1000,
                        "estimated_receive_usdc_raw": amount - fee,
                        "min_receive_usdc_raw": amount - 300_000,
                        "estimated_seconds": 20
                    }))
                    .into_response()
                }),
            )
            .route(
                "/api/v1/relayer/status",
                get(|State(mock): State<MockBaseVaultState>, headers: HeaderMap| async move {
                    if headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
                        != Some(&format!("Bearer {}", mock.api_key))
                    {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(serde_json::json!({ "error": { "code": "unauthorized", "message": "Invalid API key" } })),
                        )
                            .into_response();
                    }
                    Json(serde_json::json!({
                        "enabled": true,
                        "relayer_address": "0x6666666666666666666666666666666666666666",
                        "balances": [
                            { "rail": "base-usdc", "chain_id": 8453, "native_balance_wei": "100000000000000000", "stored_next_nonce": "1" }
                        ]
                    }))
                    .into_response()
                }),
            )
            .route(
                "/api/v1/deposits/:slot_id",
                get(
                    |State(mock): State<MockBaseVaultState>, Path(slot_id): Path<String>| async move {
                        Json(serde_json::json!({
                            "slot_id": slot_id,
                            "slot_hex": "0x0000000000000000000000000000000000000000000000000000000000000001",
                            "deposit_address": mock.deposit_address,
                            "deposit_router_address": "0x2222222222222222222222222222222222222222",
                            "total_observed_cumulative_raw": 0,
                            "total_unswept_usdc_raw": 0
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/deposits/:slot_id/sync",
                post(
                    |State(mock): State<MockBaseVaultState>, Path(slot_id): Path<String>| async move {
                        let base = *mock.cumulative_base_raw.lock().await;
                        let arb = *mock.cumulative_arb_raw.lock().await;
                        Json(serde_json::json!({
                            "slot_id": slot_id,
                            "slot_hex": "0x0000000000000000000000000000000000000000000000000000000000000001",
                            "deposit_address": mock.deposit_address,
                            "total_cumulative_usdc_raw": base + arb,
                            "total_swept_usdc_raw": 0,
                            "total_unswept_usdc_raw": base + arb,
                            "total_observed_delta_raw": base + arb,
                            "rails": [
                                { "rail": "base-usdc", "name": "Base", "short_name": "Base", "chain_id": 8453, "is_base": true, "swept_usdc_raw": 0, "unswept_usdc_raw": base, "cumulative_usdc_raw": base, "previous_observed_raw": 0, "observed_delta_raw": base, "error": null },
                                { "rail": "arb-usdc", "name": "Arbitrum One", "short_name": "Arbitrum", "chain_id": 42161, "is_base": false, "swept_usdc_raw": 0, "unswept_usdc_raw": arb, "cumulative_usdc_raw": arb, "previous_observed_raw": 0, "observed_delta_raw": arb, "error": null }
                            ],
                            "sweep_rails": []
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/withdrawals",
                post(
                    |State(mock): State<MockBaseVaultState>, Json(body): Json<Value>| async move {
                        mock.create_calls.fetch_add(1, Ordering::SeqCst);
                        if let Some(mode) = mock.withdraw_fail_mode.lock().await.clone() {
                            if mode == "503" {
                                return (
                                    StatusCode::SERVICE_UNAVAILABLE,
                                    Json(serde_json::json!({ "error": { "code": "rpc_unavailable", "message": "temporary rpc error" } })),
                                )
                                    .into_response();
                            }
                            if mode == "400" {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    Json(serde_json::json!({ "error": { "code": "amount_too_small", "message": "rejected by vault" } })),
                                )
                                    .into_response();
                            }
                        }
                        let id = body["id"].as_str().unwrap().to_string();
                        let rail = body["rail"].as_str().unwrap().to_string();
                        let recipient = body["recipient"].as_str().unwrap().to_string();
                        let amount = body["amount_usdc_raw"].as_i64().unwrap();
                        let mut map = mock.withdrawal_status.lock().await;
                        let (replay, entry) = if let Some(existing) = map.get(&id) {
                            (true, existing.clone())
                        } else {
                            let w = basevault::BaseVaultWithdrawal {
                                id: id.clone(),
                                kind: Some("user".to_string()),
                                rail: rail.clone(),
                                mode: "relay".to_string(),
                                recipient,
                                amount_usdc_raw: amount,
                                status: "submitted".to_string(),
                                tx_hash: Some("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
                                last_error: None,
                                cctp_dest_tx_hash: None,
                                cctp_forward_state: if rail == "base-usdc" { None } else { Some("PENDING".to_string()) },
                                voucher: Some(serde_json::json!({ "sig": "0x1234" })),
                            };
                            map.insert(id, w.clone());
                            (false, w)
                        };
                        (
                            if replay { StatusCode::OK } else { StatusCode::CREATED },
                            Json(serde_json::json!({ "idempotent_replay": replay, "withdrawal": entry })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/api/v1/withdrawals/:id/refresh",
                post(
                    |State(mock): State<MockBaseVaultState>, Path(id): Path<String>| async move {
                        mock.refresh_calls.fetch_add(1, Ordering::SeqCst);
                        let mut map = mock.withdrawal_status.lock().await;
                        let entry = map.get_mut(&id).expect("withdrawal exists");
                        entry.status = "confirmed".to_string();
                        if entry.rail != "base-usdc" {
                            entry.cctp_dest_tx_hash = Some(
                                "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                                    .to_string(),
                            );
                            entry.cctp_forward_state = Some("CONFIRMED".to_string());
                        }
                        Json(serde_json::json!({ "withdrawal": entry.clone() }))
                    },
                ),
            )
            .with_state(mock);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    fn test_state(db: SqlitePool) -> AppState {
        AppState {
            db,
            verifier: AuthMiniVerifier::from_issuer_background(
                AUTH_MINI_BASE_URL,
                AUTH_MINI_AUDIENCE.to_string(),
                JwksCachePolicy::default(),
            )
            .unwrap(),
            write_lock: Arc::new(Mutex::new(())),
            withdrawal_lock: Arc::new(Mutex::new(())),
            reserve_cache: Arc::new(Mutex::new(basevault::ReserveCache::default())),
        }
    }

    #[test]
    fn keccak256_matches_ethereum_standard_for_existing_api_keys() {
        assert_eq!(
            hex::encode(keccak256(b"")),
            "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
        );
    }

    #[test]
    fn parses_evm_addresses_and_rejects_invalid_inputs() {
        assert_eq!(
            parse_evm_address("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913", "address").unwrap(),
            "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913"
        );
        assert!(parse_evm_address("not-an-address", "address").is_err());
        assert!(parse_evm_address("0x1234", "address").is_err());
    }

    #[test]
    fn builtin_usdc_assets_exclude_usdt_and_bsc_and_default_eth_deposit_off() {
        let assets = builtin_assets_with_rails(None);
        assert_eq!(assets.len(), 6);
        assert!(assets.iter().all(|a| a.symbol == "USDC"));
        assert!(assets.iter().all(|a| a.chain_id != 56));
        let eth = assets.iter().find(|a| a.id == "1-USDC").unwrap();
        assert!(!eth.deposit_enabled);
        assert!(eth.withdrawal_enabled);
        let base = assets.iter().find(|a| a.id == "8453-USDC").unwrap();
        assert!(base.deposit_enabled);
        assert!(base.withdrawal_enabled);
    }

    #[tokio::test]
    async fn basevault_deposit_sync_credits_monotonic_deltas_without_private_keys() {
        let path = std::env::temp_dir().join(format!("midas-bv-dep-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let state = test_state(db.clone());
        let mock = MockBaseVaultState {
            api_key: "secret-bv-key".to_string(),
            deposit_address: "0x9999999999999999999999999999999999999999".to_string(),
            cumulative_base_raw: Arc::new(Mutex::new(25_000_000)),
            cumulative_arb_raw: Arc::new(Mutex::new(10_500_000)),
            vault_usdc_raw: Arc::new(Mutex::new(500_000_000)),
            withdraw_fail_mode: Arc::new(Mutex::new(None)),
            withdrawal_status: Arc::new(Mutex::new(HashMap::new())),
            create_calls: Arc::new(AtomicUsize::new(0)),
            refresh_calls: Arc::new(AtomicUsize::new(0)),
        };
        let (base_url, handle) = spawn_mock_basevault(mock.clone()).await;
        set_meta(&db, basevault::BASEVAULT_BASE_URL_KEY, &base_url)
            .await
            .unwrap();
        set_meta(&db, basevault::BASEVAULT_API_KEY_KEY, "secret-bv-key")
            .await
            .unwrap();

        let user_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();

        let client = load_basevault_client(&db).await.unwrap();
        let first = sync_user_deposits_with_basevault(&state, &client, &user_id)
            .await
            .unwrap();
        assert_eq!(first.credited_usd_nanos, 35_500_000_000);
        assert_eq!(
            available_balance(&db, &user_id).await.unwrap(),
            35_500_000_000
        );

        // Repeating sync with unchanged watermarks credits 0.
        let second = sync_user_deposits_with_basevault(&state, &client, &user_id)
            .await
            .unwrap();
        assert_eq!(second.credited_usd_nanos, 0);
        assert_eq!(
            available_balance(&db, &user_id).await.unwrap(),
            35_500_000_000
        );

        // New Base deposit increases watermark from 25 -> 40 USDC (+15 USDC).
        *mock.cumulative_base_raw.lock().await = 40_000_000;
        let third = sync_user_deposits_with_basevault(&state, &client, &user_id)
            .await
            .unwrap();
        assert_eq!(third.credited_usd_nanos, 15_000_000_000);
        assert_eq!(
            available_balance(&db, &user_id).await.unwrap(),
            50_500_000_000
        );

        // Zero private keys created in Midas.
        let key_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wallet_private_keys")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(key_count, 0);

        handle.abort();
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn basevault_withdrawal_supports_base_cctp_quote_retry_and_rejection_refund() {
        let path = std::env::temp_dir().join(format!("midas-bv-wd-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let state = test_state(db.clone());
        let mock = MockBaseVaultState {
            api_key: "secret-bv-key".to_string(),
            deposit_address: "0x9999999999999999999999999999999999999999".to_string(),
            cumulative_base_raw: Arc::new(Mutex::new(100_000_000)),
            cumulative_arb_raw: Arc::new(Mutex::new(0)),
            vault_usdc_raw: Arc::new(Mutex::new(500_000_000)),
            withdraw_fail_mode: Arc::new(Mutex::new(None)),
            withdrawal_status: Arc::new(Mutex::new(HashMap::new())),
            create_calls: Arc::new(AtomicUsize::new(0)),
            refresh_calls: Arc::new(AtomicUsize::new(0)),
        };
        let (base_url, handle) = spawn_mock_basevault(mock.clone()).await;
        set_meta(&db, basevault::BASEVAULT_BASE_URL_KEY, &base_url)
            .await
            .unwrap();
        set_meta(&db, basevault::BASEVAULT_API_KEY_KEY, "secret-bv-key")
            .await
            .unwrap();

        let user_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();
        let client = load_basevault_client(&db).await.unwrap();
        sync_user_deposits_with_basevault(&state, &client, &user_id)
            .await
            .unwrap();
        assert_eq!(
            available_balance(&db, &user_id).await.unwrap(),
            100_000_000_000
        );

        // Availability + live CCTP quote on Arbitrum.
        let avail = compute_withdrawal_availability(&state, "42161-USDC", Some(10_000_000_000))
            .await
            .unwrap();
        assert_eq!(avail.status, "ready");
        assert!(avail.is_cctp);
        let quote = avail.cctp_quote.unwrap();
        assert!((quote.protocol_fee_bps - 1.3).abs() < f64::EPSILON);
        assert_eq!(quote.estimated_cctp_fee_usdc_raw, 250_000);
        assert_eq!(quote.estimated_receive_usdc_raw, 9_750_000);

        // Legacy USDT withdrawal is rejected.
        let err = post_withdrawal(
            &state,
            &user_id,
            &WithdrawalRequest {
                asset_id: "1-USDT".to_string(),
                destination_address: "0x7777777777777777777777777777777777777777".to_string(),
                amount_usd_nanos: 1_000_000_000,
                note: None,
            },
            "wd-usdt",
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);

        // CCTP Arbitrum withdrawal submits, then refreshes to confirmed with destination tx hash.
        let wd = post_withdrawal(
            &state,
            &user_id,
            &WithdrawalRequest {
                asset_id: "42161-USDC".to_string(),
                destination_address: "0x7777777777777777777777777777777777777777".to_string(),
                amount_usd_nanos: 10_000_000_000,
                note: None,
            },
            "wd-arb-1",
        )
        .await
        .unwrap();
        assert_eq!(wd.status, "submitted");
        assert_eq!(wd.basevault_rail.as_deref(), Some("arb-usdc"));
        assert_eq!(wd.cctp_estimated_fee_usdc_raw, Some(250_000));
        assert_eq!(wd.cctp_estimated_receive_usdc_raw, Some(9_750_000));

        sync_withdrawal_with_basevault(&state, &wd.id)
            .await
            .unwrap();
        let confirmed = read_withdrawal_response(&db, &wd.id).await.unwrap();
        assert_eq!(confirmed.status, "completed");
        assert_eq!(
            confirmed.cctp_dest_tx_hash.as_deref(),
            Some("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(confirmed.cctp_forward_state.as_deref(), Some("CONFIRMED"));
        assert_eq!(
            available_balance(&db, &user_id).await.unwrap(),
            90_000_000_000
        );

        // 4xx rejection from BaseVault releases reserved USD back to user balance.
        *mock.withdraw_fail_mode.lock().await = Some("400".to_string());
        let rejected = post_withdrawal(
            &state,
            &user_id,
            &WithdrawalRequest {
                asset_id: "8453-USDC".to_string(),
                destination_address: "0x7777777777777777777777777777777777777777".to_string(),
                amount_usd_nanos: 5_000_000_000,
                note: None,
            },
            "wd-reject-1",
        )
        .await;
        assert!(rejected.is_err());
        assert_eq!(
            available_balance(&db, &user_id).await.unwrap(),
            90_000_000_000
        );

        // Transient 503 preserves reservation and idempotent retry settles cleanly.
        *mock.withdraw_fail_mode.lock().await = Some("503".to_string());
        let pending = post_withdrawal(
            &state,
            &user_id,
            &WithdrawalRequest {
                asset_id: "8453-USDC".to_string(),
                destination_address: "0x7777777777777777777777777777777777777777".to_string(),
                amount_usd_nanos: 5_000_000_000,
                note: None,
            },
            "wd-retry-1",
        )
        .await
        .unwrap();
        assert_eq!(pending.status, "awaiting_signer");
        assert_eq!(
            available_balance(&db, &user_id).await.unwrap(),
            85_000_000_000
        );

        *mock.withdraw_fail_mode.lock().await = None;
        sync_withdrawal_with_basevault(&state, &pending.id)
            .await
            .unwrap();
        sync_withdrawal_with_basevault(&state, &pending.id)
            .await
            .unwrap();
        let retried = read_withdrawal_response(&db, &pending.id).await.unwrap();
        assert_eq!(retried.status, "completed");
        assert_eq!(
            available_balance(&db, &user_id).await.unwrap(),
            85_000_000_000
        );

        handle.abort();
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn schema_uses_wal_and_persists_basevault_config_without_echoing_api_key() {
        let path = std::env::temp_dir().join(format!("midas-wal-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        set_meta(
            &db,
            basevault::BASEVAULT_BASE_URL_KEY,
            "https://midas-vault.ntnl.io",
        )
        .await
        .unwrap();
        set_meta(&db, basevault::BASEVAULT_API_KEY_KEY, "super-secret")
            .await
            .unwrap();
        let view = load_basevault_config_view(&db).await.unwrap();
        assert_eq!(
            view.base_url.as_deref(),
            Some("https://midas-vault.ntnl.io")
        );
        assert!(view.api_key_configured);
        let serialized = serde_json::to_string(&view).unwrap();
        assert!(!serialized.contains("super-secret"));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn transfer_provisions_human_recipient_without_private_key_and_posts_ledger() {
        let path = std::env::temp_dir().join(format!("midas-xfer-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let sender = Uuid::new_v4().to_string();
        let recipient = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&sender)
            .execute(&db)
            .await
            .unwrap();
        let mut tx = db.begin().await.unwrap();
        insert_ledger(
            &mut tx,
            LedgerInsert {
                id: &Uuid::new_v4().to_string(),
                user_id: &sender,
                kind: "deposit",
                status: "posted",
                asset_id: Some("8453-USDC"),
                amount_usd_nanos: 50_000_000_000,
                balance_delta_usd_nanos: 50_000_000_000,
                counterparty_user_id: None,
                external_reference: Some("seed-deposit"),
                note: None,
                now: "2026-01-01T00:00:00Z",
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let response = post_transfer(
            &db,
            &sender,
            &TransferRequest {
                recipient_user_id: recipient.clone(),
                amount_usd_nanos: 12_500_000_000,
                note: Some("rent".to_string()),
            },
            "xfer-1",
        )
        .await
        .unwrap();
        assert_eq!(response.amount_usd_nanos, 12_500_000_000);
        assert_eq!(
            available_balance(&db, &sender).await.unwrap(),
            37_500_000_000
        );
        assert_eq!(
            available_balance(&db, &recipient).await.unwrap(),
            12_500_000_000
        );
        let key_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wallet_private_keys")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(key_count, 0);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn migrates_existing_human_users_before_creating_fund_user_indexes() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        sqlx::query("CREATE TABLE users (id TEXT PRIMARY KEY, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)")
            .execute(&db)
            .await
            .unwrap();
        let user_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();

        migrate(&db).await.unwrap();
        assert!(table_has_column(&db, "users", "kind").await.unwrap());
        assert!(table_has_column(&db, "users", "name").await.unwrap());
        assert!(
            table_has_column(&db, "users", "manager_user_id")
                .await
                .unwrap()
        );
        assert!(table_has_column(&db, "users", "status").await.unwrap());
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT kind FROM users WHERE id=?1")
                .bind(&user_id)
                .fetch_one(&db)
                .await
                .unwrap(),
            "human"
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT name FROM sqlite_master WHERE type='index' AND name='users_kind_created_idx'")
                .fetch_one(&db)
                .await
                .unwrap(),
            "users_kind_created_idx"
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn migrates_legacy_microdollar_history_to_nanodollars_once() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        sqlx::query("DELETE FROM app_meta WHERE key=?1")
            .bind(USD_LEDGER_UNIT_KEY)
            .execute(&db)
            .await
            .unwrap();
        for (table, legacy_column, nanos_column) in USD_LEDGER_COLUMNS {
            sqlx::query(&format!(
                "ALTER TABLE {table} RENAME COLUMN {nanos_column} TO {legacy_column}"
            ))
            .execute(&db)
            .await
            .unwrap();
        }

        let user_id = Uuid::new_v4().to_string();
        let agreement_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO payment_agreements(id,owner_user_id,name,api_key_hash,api_key_prefix,created_at,updated_at) VALUES(?1,?2,'Legacy channel','legacy-key-hash','legacy-key',?3,?3)")
            .bind(&agreement_id)
            .bind(&user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        for (id, amount_usd_micros, balance_delta_usd_micros) in [
            ("legacy-transfer-out", 1_250_000_i64, -1_250_000_i64),
            ("legacy-transfer-in", 1_250_000_i64, 1_250_000_i64),
            ("legacy-charge-out", 500_000_i64, -500_000_i64),
            ("legacy-charge-in", 500_000_i64, 500_000_i64),
            ("legacy-withdrawal", 2_000_000_i64, -2_000_000_i64),
        ] {
            sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_micros,balance_delta_usd_micros,created_at) VALUES(?1,?2,'adjustment','posted',?3,?4,?5)")
                .bind(id)
                .bind(&user_id)
                .bind(amount_usd_micros)
                .bind(balance_delta_usd_micros)
                .bind(&now)
                .execute(&db)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO internal_transfers(id,sender_user_id,recipient_user_id,amount_usd_micros,sender_ledger_entry_id,recipient_ledger_entry_id,created_at) VALUES('legacy-transfer',?1,?1,1250000,'legacy-transfer-out','legacy-transfer-in',?2)")
            .bind(&user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO payment_agreement_charges(id,agreement_id,payer_user_id,amount_usd_micros,payer_ledger_entry_id,owner_ledger_entry_id,idempotency_key,created_at) VALUES('legacy-charge',?1,?2,500000,'legacy-charge-out','legacy-charge-in','legacy-idempotency',?3)")
            .bind(&agreement_id)
            .bind(&user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO withdrawals(id,user_id,asset_id,ledger_entry_id,destination_address,amount_usd_micros,status,created_at,updated_at) VALUES('legacy-withdrawal',?1,'1-USDC','legacy-withdrawal','0x0000000000000000000000000000000000000001',2000000,'completed',?2,?2)")
            .bind(&user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();

        migrate(&db).await.unwrap();
        for (table, legacy_column, nanos_column) in USD_LEDGER_COLUMNS {
            assert!(!table_has_column(&db, table, legacy_column).await.unwrap());
            assert!(table_has_column(&db, table, nanos_column).await.unwrap());
        }
        let migrated_ledger = sqlx::query("SELECT amount_usd_nanos,balance_delta_usd_nanos FROM ledger_entries WHERE id='legacy-transfer-out'")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(migrated_ledger.get::<i64, _>(0), 1_250_000_000);
        assert_eq!(migrated_ledger.get::<i64, _>(1), -1_250_000_000);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT amount_usd_nanos FROM internal_transfers WHERE id='legacy-transfer'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            1_250_000_000
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT amount_usd_nanos FROM payment_agreement_charges WHERE id='legacy-charge'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            500_000_000
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT amount_usd_nanos FROM withdrawals WHERE id='legacy-withdrawal'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            2_000_000_000
        );
        assert_eq!(
            meta(&db, USD_LEDGER_UNIT_KEY).await.unwrap().as_deref(),
            Some(USD_LEDGER_UNIT_NANODOLLARS)
        );

        migrate(&db).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT amount_usd_nanos FROM internal_transfers WHERE id='legacy-transfer'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            1_250_000_000
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn formats_usd_nanos() {
        assert_eq!(format_usd(1_250_000_000), "1.250000000");
        assert_eq!(format_usd(-1), "-0.000000001");
    }

    #[tokio::test]
    async fn available_balance_reserves_pending_withdrawals_and_ignores_rejected_entries() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let user_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();
        for (status, delta) in [
            ("posted", 2_000_000_i64),
            ("pending", -500_000),
            ("rejected", -750_000),
        ] {
            sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'adjustment',?3,0,?4,?5)")
                .bind(Uuid::new_v4().to_string())
                .bind(&user_id)
                .bind(status)
                .bind(delta)
                .bind(Utc::now().to_rfc3339())
                .execute(&db)
                .await
                .unwrap();
        }
        assert_eq!(available_balance(&db, &user_id).await.unwrap(), 1_500_000);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn ledger_entries_track_running_pre_and_post_balances() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let user_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();
        let mut tx = db.begin().await.unwrap();
        for (id, delta) in [
            ("chained-a", 1000_i64),
            ("chained-b", -400_i64),
            ("chained-c", 250_i64),
        ] {
            insert_ledger(
                &mut tx,
                LedgerInsert {
                    id,
                    user_id: &user_id,
                    kind: "adjustment",
                    status: "posted",
                    asset_id: None,
                    amount_usd_nanos: delta.abs(),
                    balance_delta_usd_nanos: delta,
                    counterparty_user_id: None,
                    external_reference: None,
                    note: None,
                    now: &now,
                },
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        let chain: Vec<(String, i64, i64)> = sqlx::query(
            "SELECT id,pre_balance_usd_nanos,post_balance_usd_nanos FROM ledger_entries WHERE user_id=?1 ORDER BY rowid",
        )
        .bind(&user_id)
        .fetch_all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
        assert_eq!(
            chain,
            vec![
                ("chained-a".to_string(), 0, 1000),
                ("chained-b".to_string(), 1000, 600),
                ("chained-c".to_string(), 600, 850),
            ]
        );
        assert_eq!(available_balance(&db, &user_id).await.unwrap(), 850);
        // A released (rejected) reservation subtracts itself back out without
        // rewriting any recorded chain value.
        sqlx::query("UPDATE ledger_entries SET status='rejected' WHERE id='chained-b'")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(available_balance(&db, &user_id).await.unwrap(), 1250);
        let chain_after: Vec<(i64, i64)> = sqlx::query(
            "SELECT pre_balance_usd_nanos,post_balance_usd_nanos FROM ledger_entries ORDER BY rowid",
        )
        .fetch_all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
        assert_eq!(chain_after, vec![(0, 1000), (1000, 600), (600, 850)]);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn backfills_running_balances_for_legacy_ledger_rows() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        sqlx::query("CREATE TABLE users (id TEXT PRIMARY KEY, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE ledger_entries (id TEXT PRIMARY KEY,user_id TEXT NOT NULL,kind TEXT NOT NULL,status TEXT NOT NULL,asset_id TEXT,amount_usd_nanos INTEGER NOT NULL,balance_delta_usd_nanos INTEGER NOT NULL,counterparty_user_id TEXT,external_reference TEXT UNIQUE,note TEXT,created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,posted_at TEXT)")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE payment_agreement_charges (id TEXT PRIMARY KEY,agreement_id TEXT NOT NULL,payer_user_id TEXT NOT NULL,amount_usd_nanos INTEGER NOT NULL,payer_ledger_entry_id TEXT NOT NULL,owner_ledger_entry_id TEXT NOT NULL,idempotency_key TEXT NOT NULL,created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,UNIQUE(agreement_id,idempotency_key))")
            .execute(&db)
            .await
            .unwrap();
        let user_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();
        for (id, status, delta) in [
            ("legacy-a", "posted", 2_000_000_i64),
            ("legacy-b", "pending", -500_000_i64),
            ("legacy-c", "rejected", -750_000_i64),
        ] {
            sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'adjustment',?3,0,?4,?5)")
                .bind(id)
                .bind(&user_id)
                .bind(status)
                .bind(delta)
                .bind(&now)
                .execute(&db)
                .await
                .unwrap();
        }
        migrate(&db).await.unwrap();
        assert!(
            table_has_column(&db, "ledger_entries", "pre_balance_usd_nanos")
                .await
                .unwrap()
        );
        assert!(
            table_has_column(&db, "ledger_entries", "post_balance_usd_nanos")
                .await
                .unwrap()
        );
        assert!(
            table_has_column(&db, "payment_agreement_charges", "batch_id")
                .await
                .unwrap()
        );
        let chain: Vec<(i64, i64)> = sqlx::query(
            "SELECT pre_balance_usd_nanos,post_balance_usd_nanos FROM ledger_entries ORDER BY rowid",
        )
        .fetch_all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
        assert_eq!(
            chain,
            vec![(0, 2_000_000), (2_000_000, 1_500_000), (1_500_000, 750_000)]
        );
        assert_eq!(available_balance(&db, &user_id).await.unwrap(), 1_500_000);
        let _ = std::fs::remove_file(path);
    }

    async fn seed_charge_batch_world(
        db: &SqlitePool,
    ) -> (PaymentAgreement, String, String, String, String) {
        let owner = Uuid::new_v4().to_string();
        let payer_a = Uuid::new_v4().to_string();
        let payer_b = Uuid::new_v4().to_string();
        let unbound = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        for user_id in [&owner, &payer_a, &payer_b, &unbound] {
            sqlx::query("INSERT INTO users(id) VALUES(?1)")
                .bind(user_id)
                .execute(db)
                .await
                .unwrap();
        }
        for (user_id, amount) in [(&payer_a, 2_000_000_i64), (&payer_b, 1_000_000_i64)] {
            sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'adjustment','posted',?3,?3,?4)")
                .bind(Uuid::new_v4().to_string())
                .bind(user_id)
                .bind(amount)
                .bind(&now)
                .execute(db)
                .await
                .unwrap();
        }
        let agreement_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO payment_agreements(id,owner_user_id,name,api_key_hash,api_key_prefix,created_at,updated_at) VALUES(?1,?2,'Meter','hash','midas_agreement_test',?3,?3)")
            .bind(&agreement_id)
            .bind(&owner)
            .bind(&now)
            .execute(db)
            .await
            .unwrap();
        for user_id in [&payer_a, &payer_b] {
            sqlx::query("INSERT INTO payment_agreement_bindings(agreement_id,user_id,created_at) VALUES(?1,?2,?3)")
                .bind(&agreement_id)
                .bind(user_id)
                .bind(&now)
                .execute(db)
                .await
                .unwrap();
        }
        let agreement = PaymentAgreement {
            id: agreement_id,
            owner_user_id: owner.clone(),
            name: "Meter".to_string(),
            api_key_prefix: "midas_agreement_test".to_string(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        (agreement, owner, payer_a, payer_b, unbound)
    }

    fn charge_item(user_id: &str, amount_usd_nanos: i64) -> PaymentAgreementChargeInput {
        PaymentAgreementChargeInput {
            user_id: user_id.to_string(),
            amount_usd_nanos,
            reference: None,
        }
    }

    #[tokio::test]
    async fn payment_agreement_charge_batch_settles_atomically_and_replays_idempotently() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let (agreement, owner, payer_a, payer_b, _unbound) = seed_charge_batch_world(&db).await;
        let input = PaymentAgreementChargeBatchInput {
            items: vec![
                PaymentAgreementChargeInput {
                    user_id: payer_a.clone(),
                    amount_usd_nanos: 300_000,
                    reference: Some("meter:1".to_string()),
                },
                charge_item(&payer_b, 100_000),
                charge_item(&payer_a, 200_000),
            ],
        };
        let items = normalize_payment_agreement_charge_batch(&input).unwrap();
        let batch = post_payment_agreement_charge_batch(&db, &agreement, &items, "batch-key")
            .await
            .unwrap();
        assert_eq!(batch.charges.len(), 3);
        assert_eq!(available_balance(&db, &payer_a).await.unwrap(), 1_500_000);
        assert_eq!(available_balance(&db, &payer_b).await.unwrap(), 900_000);
        assert_eq!(available_balance(&db, &owner).await.unwrap(), 600_000);
        let payer_posts: Vec<i64> = sqlx::query_scalar(
            "SELECT post_balance_usd_nanos FROM ledger_entries WHERE user_id=?1 AND kind='transfer_out' ORDER BY rowid",
        )
        .bind(&payer_a)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(payer_posts, vec![1_700_000, 1_500_000]);
        let keys: Vec<String> = sqlx::query_scalar(
            "SELECT idempotency_key FROM payment_agreement_charges ORDER BY rowid",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(keys, vec!["batch-key:0", "batch-key:1", "batch-key:2"]);
        let replay = post_payment_agreement_charge_batch(&db, &agreement, &items, "batch-key")
            .await
            .unwrap();
        assert_eq!(replay.id, batch.id);
        assert_eq!(
            replay
                .charges
                .iter()
                .map(|charge| charge.id.clone())
                .collect::<Vec<_>>(),
            batch
                .charges
                .iter()
                .map(|charge| charge.id.clone())
                .collect::<Vec<_>>()
        );
        let charges: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payment_agreement_charges")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(charges, 3);
        let batches: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM payment_agreement_charge_batches")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(batches, 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn payment_agreement_charge_batch_rejects_everything_on_any_failed_item() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let (agreement, _owner, payer_a, payer_b, unbound) = seed_charge_batch_world(&db).await;

        let unbound_input = PaymentAgreementChargeBatchInput {
            items: vec![charge_item(&payer_a, 1000), charge_item(&unbound, 1000)],
        };
        let items = normalize_payment_agreement_charge_batch(&unbound_input).unwrap();
        let error = post_payment_agreement_charge_batch(&db, &agreement, &items, "atomic-1")
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(error.message.contains(&unbound));

        let aggregate_input = PaymentAgreementChargeBatchInput {
            items: vec![
                charge_item(&payer_a, 1_200_000),
                charge_item(&payer_a, 1_200_000),
            ],
        };
        let items = normalize_payment_agreement_charge_batch(&aggregate_input).unwrap();
        let error = post_payment_agreement_charge_batch(&db, &agreement, &items, "atomic-2")
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(error.message.contains(&payer_a));

        let mixed_input = PaymentAgreementChargeBatchInput {
            items: vec![
                charge_item(&payer_a, 1_000_000),
                charge_item(&payer_b, 1_100_000),
            ],
        };
        let items = normalize_payment_agreement_charge_batch(&mixed_input).unwrap();
        let error = post_payment_agreement_charge_batch(&db, &agreement, &items, "atomic-3")
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(error.message.contains(&payer_b));
        let charges: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payment_agreement_charges")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(charges, 0);
        let batches: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM payment_agreement_charge_batches")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(batches, 0);
        assert_eq!(available_balance(&db, &payer_a).await.unwrap(), 2_000_000);
        assert_eq!(available_balance(&db, &payer_b).await.unwrap(), 1_000_000);

        // A cumulative total exactly equal to the available balance is allowed.
        let boundary_input = PaymentAgreementChargeBatchInput {
            items: vec![
                charge_item(&payer_a, 1_000_000),
                charge_item(&payer_a, 1_000_000),
            ],
        };
        let items = normalize_payment_agreement_charge_batch(&boundary_input).unwrap();
        let batch = post_payment_agreement_charge_batch(&db, &agreement, &items, "atomic-4")
            .await
            .unwrap();
        assert_eq!(batch.charges.len(), 2);
        assert_eq!(available_balance(&db, &payer_a).await.unwrap(), 0);
        assert_eq!(available_balance(&db, &payer_b).await.unwrap(), 1_000_000);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn payment_agreement_charge_batch_validates_limits_and_item_shapes() {
        let user_id = Uuid::new_v4().to_string();
        let empty = PaymentAgreementChargeBatchInput { items: vec![] };
        let error = normalize_payment_agreement_charge_batch(&empty).unwrap_err();
        assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(error.message.contains("1 to 500"));

        let too_many = PaymentAgreementChargeBatchInput {
            items: (0..=MAX_PAYMENT_AGREEMENT_CHARGE_BATCH_ITEMS)
                .map(|_| charge_item(&user_id, 1))
                .collect(),
        };
        assert!(
            normalize_payment_agreement_charge_batch(&too_many)
                .unwrap_err()
                .message
                .contains("1 to 500")
        );

        let zero_amount = PaymentAgreementChargeBatchInput {
            items: vec![charge_item(&user_id, 0)],
        };
        assert!(
            normalize_payment_agreement_charge_batch(&zero_amount)
                .unwrap_err()
                .message
                .contains("items[0].amount_usd_nanos")
        );

        let bad_uuid = PaymentAgreementChargeBatchInput {
            items: vec![charge_item(&user_id, 1), charge_item("not-a-uuid", 1)],
        };
        assert!(
            normalize_payment_agreement_charge_batch(&bad_uuid)
                .unwrap_err()
                .message
                .contains("items[1].user_id")
        );

        let bad_reference = PaymentAgreementChargeBatchInput {
            items: vec![PaymentAgreementChargeInput {
                user_id: user_id.clone(),
                amount_usd_nanos: 1,
                reference: Some("x".repeat(121)),
            }],
        };
        assert!(
            normalize_payment_agreement_charge_batch(&bad_reference)
                .unwrap_err()
                .message
                .contains("payment reference")
        );

        let ok = normalize_payment_agreement_charge_batch(&PaymentAgreementChargeBatchInput {
            items: vec![charge_item(&user_id, 5)],
        })
        .unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].amount_usd_nanos, 5);
    }

    #[tokio::test]
    async fn admin_adjustments_post_signed_immutable_entries_for_human_and_fund_accounts() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let human = Uuid::new_v4().to_string();
        let fund = Uuid::new_v4().to_string();
        let operator = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&human)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO users(id,kind,name,status) VALUES(?1,'fund','Partner fund','active')",
        )
        .bind(&fund)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO fund_user_api_keys(user_id,api_key_hash,api_key_prefix) VALUES(?1,'test-hash','test-prefix')")
            .bind(&fund)
            .execute(&db)
            .await
            .unwrap();
        let credit = post_admin_adjustment(
            &db,
            &operator,
            &AdminAdjustmentInput {
                user_id: human.clone(),
                amount_usd_nanos: 12_990_000_000,
                note: Some("Manual settlement correction".to_string()),
            },
        )
        .await
        .unwrap();
        assert_eq!(credit.user_id, human);
        assert_eq!(credit.operator_user_id, Some(operator.clone()));
        assert_eq!(credit.kind, "adjustment");
        assert_eq!(credit.status, "posted");
        assert_eq!(credit.amount_usd_nanos, 12_990_000_000);
        assert_eq!(credit.balance_delta_usd_nanos, 12_990_000_000);
        assert_eq!(credit.note.as_deref(), Some("Manual settlement correction"));
        assert_eq!(
            credit.external_reference,
            Some(format!("adjustment:{}", credit.id))
        );
        assert!(credit.posted_at.is_some());

        let debit = post_admin_adjustment(
            &db,
            &operator,
            &AdminAdjustmentInput {
                user_id: fund.clone(),
                amount_usd_nanos: -2_000_000,
                note: Some("   ".to_string()),
            },
        )
        .await
        .unwrap();
        assert_eq!(debit.user_id, fund);
        assert_eq!(debit.operator_user_id, Some(operator.clone()));
        assert_eq!(debit.amount_usd_nanos, 2_000_000);
        assert_eq!(debit.balance_delta_usd_nanos, -2_000_000);
        assert_eq!(debit.note, None);

        assert_eq!(
            available_balance(&db, &human).await.unwrap(),
            12_990_000_000
        );
        assert_eq!(available_balance(&db, &fund).await.unwrap(), -2_000_000);
        let funds = load_fund_users(&db).await.unwrap();
        assert_eq!(funds.len(), 1);
        assert_eq!(funds[0].available_usd_nanos, -2_000_000);

        let adjustment_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM adjustments")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(adjustment_count, 2);
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT operator_user_id FROM adjustments WHERE ledger_entry_id=?1"
            )
            .bind(&credit.id)
            .fetch_one(&db)
            .await
            .unwrap(),
            operator
        );

        let page = load_admin_ledger(
            &db,
            admin_ledger_filters(AdminLedgerQuery {
                kind: Some("adjustment".to_string()),
                ..Default::default()
            })
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(page.total, 2);
        assert!(page.entries.iter().all(|entry| entry.status == "posted"
            && entry.posted_at.is_some()
            && entry.operator_user_id.as_deref() == Some(operator.as_str())));

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn admin_adjustments_reject_zero_overflow_and_unknown_targets_without_ledger_writes() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let user_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();

        for amount_usd_nanos in [0, i64::MIN] {
            let error = post_admin_adjustment(
                &db,
                &user_id,
                &AdminAdjustmentInput {
                    user_id: user_id.clone(),
                    amount_usd_nanos,
                    note: None,
                },
            )
            .await
            .unwrap_err();
            assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let unknown = post_admin_adjustment(
            &db,
            &user_id,
            &AdminAdjustmentInput {
                user_id: Uuid::new_v4().to_string(),
                amount_usd_nanos: 1_000,
                note: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
        let entries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ledger_entries")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(entries, 0);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn migrate_rebuilds_adjustments_without_the_operator_foreign_key() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let target = Uuid::new_v4().to_string();
        let operator = Uuid::new_v4().to_string();
        let ledger_entry_id = Uuid::new_v4().to_string();
        let adjustment_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query("DROP TABLE adjustments")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE adjustments (id TEXT PRIMARY KEY,user_id TEXT NOT NULL REFERENCES users(id),operator_user_id TEXT NOT NULL REFERENCES users(id),ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO users(id) VALUES(?1),(?2)")
            .bind(&target)
            .bind(&operator)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'adjustment','posted',1000,1000,?3)")
            .bind(&ledger_entry_id)
            .bind(&target)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO adjustments(id,user_id,operator_user_id,ledger_entry_id,created_at) VALUES(?1,?2,?3,?4,?5)")
            .bind(&adjustment_id)
            .bind(&target)
            .bind(&operator)
            .bind(&ledger_entry_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();

        migrate(&db).await.unwrap();

        let foreign_key_columns: Vec<String> = sqlx::query("PRAGMA foreign_key_list(adjustments)")
            .fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<String, _>(3))
            .collect();
        assert_eq!(foreign_key_columns.len(), 2);
        assert!(foreign_key_columns.contains(&"user_id".to_string()));
        assert!(foreign_key_columns.contains(&"ledger_entry_id".to_string()));
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT operator_user_id FROM adjustments WHERE id=?1")
                .bind(&adjustment_id)
                .fetch_one(&db)
                .await
                .unwrap(),
            operator
        );

        let second_entry_id = Uuid::new_v4().to_string();
        let missing_operator = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'adjustment','posted',1000,1000,?3)")
            .bind(&second_entry_id)
            .bind(&target)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO adjustments(id,user_id,operator_user_id,ledger_entry_id,created_at) VALUES(?1,?2,?3,?4,?5)")
            .bind(Uuid::new_v4().to_string())
            .bind(&target)
            .bind(&missing_operator)
            .bind(&second_entry_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn admin_reports_balances_and_chain_transaction_metadata_for_ledger_entries() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let user_id = Uuid::new_v4().to_string();
        let counterparty_user_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO users(id) VALUES(?1),(?2)")
            .bind(&user_id)
            .bind(&counterparty_user_id)
            .execute(&db)
            .await
            .unwrap();
        let wallet_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO wallet_addresses(id,user_id,chain_id,address,custody_status,created_at) VALUES(?1,?2,1,'0x0000000000000000000000000000000000000099','configured',?3)")
            .bind(&wallet_id)
            .bind(&user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        let deposit_ledger_id = Uuid::new_v4().to_string();
        let withdrawal_ledger_id = Uuid::new_v4().to_string();
        let transfer_ledger_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,asset_id,amount_usd_nanos,balance_delta_usd_nanos,counterparty_user_id,external_reference,created_at) VALUES(?1,?2,'deposit','posted','56-USDT',2500000,2500000,NULL,'deposit-reference',?3),(?4,?2,'withdrawal','posted','1-USDC',750000,-750000,NULL,'withdrawal-reference',?3),(?5,?2,'transfer_out','posted',NULL,200000,-200000,?6,'transfer-reference',?3)")
            .bind(&deposit_ledger_id)
            .bind(&user_id)
            .bind(&now)
            .bind(&withdrawal_ledger_id)
            .bind(&transfer_ledger_id)
            .bind(&counterparty_user_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO deposits(id,user_id,wallet_address_id,asset_id,ledger_entry_id,transaction_hash,log_index,raw_amount,sweep_status,created_at) VALUES(?1,?2,?3,'56-USDT',?4,'0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',0,'2500000000000000000','queued',?5)")
            .bind(Uuid::new_v4().to_string())
            .bind(&user_id)
            .bind(&wallet_id)
            .bind(&deposit_ledger_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO withdrawals(id,user_id,asset_id,ledger_entry_id,destination_address,amount_usd_nanos,transaction_hash,status,created_at,updated_at) VALUES(?1,?2,'1-USDC',?3,'0x0000000000000000000000000000000000000001',750000,'0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','completed',?4,?4)")
            .bind(Uuid::new_v4().to_string())
            .bind(&user_id)
            .bind(&withdrawal_ledger_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();

        let balances = load_admin_balances(&db).await.unwrap();
        assert_eq!(balances.summary.user_count, 2);
        assert_eq!(balances.summary.funded_user_count, 1);
        assert_eq!(balances.summary.total_available_usd_nanos, 1_550_000);
        assert_eq!(balances.users[0].user_id, user_id);
        let personal_ledger = load_user_ledger(&db, &user_id).await.unwrap();
        let personal_deposit = personal_ledger
            .iter()
            .find(|entry| entry.kind == "deposit")
            .unwrap();
        assert_eq!(
            personal_deposit.network_name.as_deref(),
            Some("BNB Smart Chain")
        );
        assert!(personal_deposit.transaction_hash.is_some());
        assert!(
            personal_ledger
                .iter()
                .find(|entry| entry.kind == "transfer_out")
                .unwrap()
                .transaction_hash
                .is_none()
        );
        let ledger = load_admin_ledger(
            &db,
            admin_ledger_filters(AdminLedgerQuery::default()).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(ledger.total, 3);
        let deposit = ledger
            .entries
            .iter()
            .find(|entry| entry.kind == "deposit")
            .unwrap();
        assert_eq!(deposit.network_name.as_deref(), Some("BNB Smart Chain"));
        assert_eq!(deposit.asset_symbol.as_deref(), Some("USDT"));
        assert!(deposit.transaction_hash.is_some());
        let withdrawal = ledger
            .entries
            .iter()
            .find(|entry| entry.kind == "withdrawal")
            .unwrap();
        assert_eq!(withdrawal.network_name.as_deref(), Some("Ethereum"));
        assert_eq!(withdrawal.asset_symbol.as_deref(), Some("USDC"));
        assert!(withdrawal.transaction_hash.is_some());
        let transfer = ledger
            .entries
            .iter()
            .find(|entry| entry.kind == "transfer_out")
            .unwrap();
        assert!(transfer.network_name.is_none());
        assert!(transfer.transaction_hash.is_none());
        let first_page = load_admin_ledger(
            &db,
            admin_ledger_filters(AdminLedgerQuery {
                limit: Some(1),
                ..Default::default()
            })
            .unwrap(),
        )
        .await
        .unwrap();
        let second_page = load_admin_ledger(
            &db,
            admin_ledger_filters(AdminLedgerQuery {
                limit: Some(1),
                offset: Some(1),
                ..Default::default()
            })
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(first_page.total, 3);
        assert_ne!(first_page.entries[0].id, second_page.entries[0].id);
        let deposits = load_admin_ledger(
            &db,
            admin_ledger_filters(AdminLedgerQuery {
                kind: Some("deposit".to_string()),
                limit: Some(1),
                ..Default::default()
            })
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(deposits.total, 1);
        assert_eq!(deposits.entries.len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn idempotency_resource_is_scoped_to_user_and_payment_kind() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let user_id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO payment_operations(id,user_id,kind,idempotency_key,resource_id,status,created_at,updated_at) VALUES(?1,?2,'transfer','same-key','transfer-id','completed',?3,?3)")
            .bind(Uuid::new_v4().to_string())
            .bind(&user_id)
            .bind(Utc::now().to_rfc3339())
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            operation_resource(&db, &user_id, "transfer", "same-key")
                .await
                .unwrap()
                .as_deref(),
            Some("transfer-id")
        );
        assert_eq!(
            operation_resource(&db, &user_id, "withdrawal", "same-key")
                .await
                .unwrap(),
            None
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn withdrawal_targets_are_distinct_per_asset_and_keep_their_note() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let user_id = Uuid::new_v4().to_string();
        let address = "0x0000000000000000000000000000000000000001";
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&user_id)
            .execute(&db)
            .await
            .unwrap();
        for asset_id in ["1-USDC", "1-USDT"] {
            let ledger_id = Uuid::new_v4().to_string();
            sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,asset_id,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'withdrawal','posted',?3,1000000,-1000000,?4)")
                .bind(&ledger_id)
                .bind(&user_id)
                .bind(asset_id)
                .bind(&now)
                .execute(&db)
                .await
                .unwrap();
            sqlx::query("INSERT INTO withdrawals(id,user_id,asset_id,ledger_entry_id,destination_address,amount_usd_nanos,transaction_hash,status,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,1000000,?6,'completed',?7,?7)")
                .bind(Uuid::new_v4().to_string())
                .bind(&user_id)
                .bind(asset_id)
                .bind(&ledger_id)
                .bind(address)
                .bind(format!("0x{}", Uuid::new_v4().simple()))
                .bind(&now)
                .execute(&db)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO withdrawal_target_notes(id,user_id,asset_id,address,label,created_at,updated_at) VALUES(?1,?2,'1-USDC',?3,'Treasury USDC',?4,?4)")
            .bind(Uuid::new_v4().to_string())
            .bind(&user_id)
            .bind(address)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        let targets = load_withdrawal_targets(&db, &user_id).await.unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(
            targets
                .iter()
                .find(|target| target.asset_id == "1-USDC")
                .unwrap()
                .label
                .as_deref(),
            Some("Treasury USDC")
        );
        assert!(
            targets
                .iter()
                .find(|target| target.asset_id == "1-USDT")
                .unwrap()
                .label
                .is_none()
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn agreement_owner_can_bind_their_own_payment_channel() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let owner_user_id = Uuid::new_v4().to_string();
        let agreement_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&owner_user_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO payment_agreements(id,owner_user_id,name,api_key_hash,api_key_prefix,created_at,updated_at) VALUES(?1,?2,'Internal billing','hash','midas_agreement_test',?3,?3)")
            .bind(&agreement_id)
            .bind(&owner_user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        let binding_created_at =
            create_payment_agreement_binding(&db, &agreement_id, &owner_user_id)
                .await
                .unwrap();
        assert!(!binding_created_at.is_empty());
        assert_eq!(
            create_payment_agreement_binding(&db, &agreement_id, &owner_user_id)
                .await
                .unwrap(),
            binding_created_at
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM payment_agreement_bindings WHERE agreement_id=?1 AND user_id=?2")
                .bind(&agreement_id)
                .bind(&owner_user_id)
                .fetch_one(&db)
                .await
                .unwrap(),
            1
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn only_the_owner_can_rotate_an_agreement_api_key() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let owner_user_id = Uuid::new_v4().to_string();
        let other_user_id = Uuid::new_v4().to_string();
        let agreement_id = Uuid::new_v4().to_string();
        let old_api_key = "midas_agreement_old";
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO users(id) VALUES(?1),(?2)")
            .bind(&owner_user_id)
            .bind(&other_user_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO payment_agreements(id,owner_user_id,name,api_key_hash,api_key_prefix,created_at,updated_at) VALUES(?1,?2,'Internal billing',?3,'midas_agreement_old',?4,?4)")
            .bind(&agreement_id)
            .bind(&owner_user_id)
            .bind(payment_agreement_api_key_hash(old_api_key))
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        let rotated =
            rotate_payment_agreement_api_key_for_owner(&db, &agreement_id, &owner_user_id)
                .await
                .unwrap();
        assert_ne!(rotated.api_key, old_api_key);
        assert!(
            read_payment_agreement_for_api_key(&db, &agreement_id, &rotated.api_key)
                .await
                .is_ok()
        );
        assert!(
            read_payment_agreement_for_api_key(&db, &agreement_id, old_api_key)
                .await
                .is_err()
        );
        match rotate_payment_agreement_api_key_for_owner(&db, &agreement_id, &other_user_id).await {
            Err(error) => assert_eq!(error.status, StatusCode::FORBIDDEN),
            Ok(_) => panic!("a non-owner rotated the agreement API key"),
        }
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn automatic_payment_charge_is_idempotent_and_posts_a_balanced_pair() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let owner_user_id = Uuid::new_v4().to_string();
        let payer_user_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO users(id) VALUES(?1),(?2)")
            .bind(&owner_user_id)
            .bind(&payer_user_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'adjustment','posted',2000000,2000000,?3)")
            .bind(Uuid::new_v4().to_string())
            .bind(&payer_user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        let agreement = PaymentAgreement {
            id: Uuid::new_v4().to_string(),
            owner_user_id: owner_user_id.clone(),
            name: "1Exchange".to_string(),
            api_key_prefix: "midas_agreement_test".to_string(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let api_key = new_payment_agreement_api_key();
        sqlx::query("INSERT INTO payment_agreements(id,owner_user_id,name,api_key_hash,api_key_prefix,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?6)")
            .bind(&agreement.id)
            .bind(&agreement.owner_user_id)
            .bind(&agreement.name)
            .bind(payment_agreement_api_key_hash(&api_key))
            .bind(&agreement.api_key_prefix)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO payment_agreement_bindings(agreement_id,user_id,created_at) VALUES(?1,?2,?3)")
            .bind(&agreement.id)
            .bind(&payer_user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        let charge = post_payment_agreement_charge(
            &db,
            &agreement,
            &payer_user_id,
            750_000,
            Some("1ex:cash:charge"),
            "billing-cycle-2026-09",
        )
        .await
        .unwrap();
        let retry = post_payment_agreement_charge(
            &db,
            &agreement,
            &payer_user_id,
            750_000,
            Some("1ex:cash:charge"),
            "billing-cycle-2026-09",
        )
        .await
        .unwrap();
        assert_eq!(charge.id, retry.id);
        assert_eq!(
            available_balance(&db, &payer_user_id).await.unwrap(),
            1_250_000
        );
        assert_eq!(
            available_balance(&db, &owner_user_id).await.unwrap(),
            750_000
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM payment_agreement_charges")
                .fetch_one(&db)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM ledger_entries WHERE external_reference LIKE 'agreement:%'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            2
        );
        let unbound_user_id = Uuid::new_v4().to_string();
        let summaries = payment_agreement_payer_summaries(
            &db,
            &agreement.id,
            &[payer_user_id.clone(), unbound_user_id.clone()],
        )
        .await
        .unwrap();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].user_id, payer_user_id);
        assert!(summaries[0].bound);
        assert_eq!(summaries[0].total_paid_usd_nanos, 750_000);
        assert_eq!(summaries[0].charge_count, 1);
        assert!(summaries[0].last_charged_at.is_some());
        assert_eq!(summaries[1].user_id, unbound_user_id);
        assert!(!summaries[1].bound);
        assert_eq!(summaries[1].total_paid_usd_nanos, 0);
        assert_eq!(summaries[1].charge_count, 0);
        assert!(summaries[1].last_charged_at.is_none());
        assert!(payment_agreement_summary_user_ids(Vec::new()).is_err());
        assert!(payment_agreement_summary_user_ids(vec!["not-a-uuid".to_owned()]).is_err());
        sqlx::query("DELETE FROM payment_agreement_bindings WHERE agreement_id=?1 AND user_id=?2")
            .bind(&agreement.id)
            .bind(&payer_user_id)
            .execute(&db)
            .await
            .unwrap();
        let rejected = post_payment_agreement_charge(
            &db,
            &agreement,
            &payer_user_id,
            1,
            None,
            "billing-cycle-2026-10",
        )
        .await
        .unwrap_err();
        assert_eq!(rejected.status, StatusCode::CONFLICT);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn automatic_payment_payout_is_idempotent_and_posts_a_balanced_pair() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let owner_user_id = Uuid::new_v4().to_string();
        let recipient_user_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO users(id) VALUES(?1),(?2)")
            .bind(&owner_user_id)
            .bind(&recipient_user_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'adjustment','posted',2000000,2000000,?3)")
            .bind(Uuid::new_v4().to_string())
            .bind(&owner_user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        let agreement = PaymentAgreement {
            id: Uuid::new_v4().to_string(),
            owner_user_id: owner_user_id.clone(),
            name: "1Exchange USD".to_string(),
            api_key_prefix: "midas_agreement_test".to_string(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        sqlx::query("INSERT INTO payment_agreements(id,owner_user_id,name,api_key_hash,api_key_prefix,created_at,updated_at) VALUES(?1,?2,?3,'hash',?4,?5,?5)")
            .bind(&agreement.id)
            .bind(&agreement.owner_user_id)
            .bind(&agreement.name)
            .bind(&agreement.api_key_prefix)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO payment_agreement_bindings(agreement_id,user_id,created_at) VALUES(?1,?2,?3)")
            .bind(&agreement.id)
            .bind(&recipient_user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();

        let unbound = post_payment_agreement_payout(
            &db,
            &agreement,
            &Uuid::new_v4().to_string(),
            1,
            None,
            "cash-out-unbound",
        )
        .await
        .unwrap_err();
        assert_eq!(unbound.status, StatusCode::CONFLICT);
        let insufficient = post_payment_agreement_payout(
            &db,
            &agreement,
            &recipient_user_id,
            2_000_001,
            None,
            "cash-out-insufficient",
        )
        .await
        .unwrap_err();
        assert_eq!(insufficient.status, StatusCode::CONFLICT);

        let payout = post_payment_agreement_payout(
            &db,
            &agreement,
            &recipient_user_id,
            750_000,
            Some("1ex:cash:out"),
            "cash-out-2026-09",
        )
        .await
        .unwrap();
        let retry = post_payment_agreement_payout(
            &db,
            &agreement,
            &recipient_user_id,
            750_000,
            Some("1ex:cash:out"),
            "cash-out-2026-09",
        )
        .await
        .unwrap();
        assert_eq!(payout.id, retry.id);
        assert_eq!(payout.reference.as_deref(), Some("1ex:cash:out"));
        assert_eq!(
            available_balance(&db, &owner_user_id).await.unwrap(),
            1_250_000
        );
        assert_eq!(
            available_balance(&db, &recipient_user_id).await.unwrap(),
            750_000
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM payment_agreement_payouts")
                .fetch_one(&db)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM ledger_entries WHERE note LIKE 'Automatic payout: 1Exchange USD · 1ex:cash:out'",
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            2
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn fund_user_has_no_deposit_wallet_and_uses_transfer_ledger() {
        let path = std::env::temp_dir().join(format!("midas-{}.sqlite3", Uuid::new_v4()));
        let db = open_db(&path).await.unwrap();
        migrate(&db).await.unwrap();
        let manager_user_id = Uuid::new_v4().to_string();
        let fund_user_id = Uuid::new_v4().to_string();
        let recipient_user_id = Uuid::new_v4().to_string();
        let api_key = new_fund_user_api_key();
        let now = Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO users(id) VALUES(?1)")
            .bind(&manager_user_id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO users(id,kind,name,manager_user_id,status,created_at) VALUES(?1,'fund','1Exchange Settlement',?2,'active',?3)")
            .bind(&fund_user_id)
            .bind(&manager_user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO fund_user_api_keys(user_id,api_key_hash,api_key_prefix,created_at,rotated_at) VALUES(?1,?2,'midas_fund_test',?3,?3)")
            .bind(&fund_user_id)
            .bind(fund_user_api_key_hash(&api_key))
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO ledger_entries(id,user_id,kind,status,amount_usd_nanos,balance_delta_usd_nanos,created_at) VALUES(?1,?2,'adjustment','posted',2000000,2000000,?3)")
            .bind(Uuid::new_v4().to_string())
            .bind(&manager_user_id)
            .bind(&now)
            .execute(&db)
            .await
            .unwrap();

        let fund = read_fund_user(&db, &fund_user_id).await.unwrap();
        assert_eq!(fund.name, "1Exchange Settlement");
        assert_eq!(fund.available_usd_nanos, 0);

        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM wallet_addresses WHERE user_id=?1")
                .bind(&fund_user_id)
                .fetch_one(&db)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            fund_user_id_for_api_key(&db, &api_key).await.unwrap(),
            fund_user_id
        );
        assert_eq!(
            fund_user_id_for_api_key(&db, "midas_fund_invalid")
                .await
                .unwrap_err()
                .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM fund_user_api_keys WHERE api_key_hash=?1"
            )
            .bind(fund_user_api_key_hash(&api_key))
            .fetch_one(&db)
            .await
            .unwrap(),
            1
        );

        let transfer = post_transfer(
            &db,
            &manager_user_id,
            &TransferRequest {
                recipient_user_id: fund_user_id.clone(),
                amount_usd_nanos: 750_000,
                note: Some("1ex:midas:in:test".to_string()),
            },
            "fund-user-transfer",
        )
        .await
        .unwrap();
        let retry = post_transfer(
            &db,
            &manager_user_id,
            &TransferRequest {
                recipient_user_id: fund_user_id.clone(),
                amount_usd_nanos: 750_000,
                note: Some("ignored after idempotency".to_string()),
            },
            "fund-user-transfer",
        )
        .await
        .unwrap();
        assert_eq!(transfer.id, retry.id);
        assert_eq!(
            available_balance(&db, &manager_user_id).await.unwrap(),
            1_250_000
        );
        assert_eq!(
            available_balance(&db, &fund_user_id).await.unwrap(),
            750_000
        );
        post_transfer(
            &db,
            &fund_user_id,
            &TransferRequest {
                recipient_user_id: recipient_user_id.clone(),
                amount_usd_nanos: 500_000,
                note: Some("1ex:midas:out:test".to_string()),
            },
            "fund-user-payout",
        )
        .await
        .unwrap();
        assert_eq!(
            available_balance(&db, &fund_user_id).await.unwrap(),
            250_000
        );
        assert_eq!(
            available_balance(&db, &recipient_user_id).await.unwrap(),
            500_000
        );
        assert_eq!(load_user_ledger(&db, &fund_user_id).await.unwrap().len(), 2);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM wallet_addresses WHERE user_id=?1")
                .bind(&fund_user_id)
                .fetch_one(&db)
                .await
                .unwrap(),
            0
        );
        let summaries = load_inbound_transfer_summaries(
            &db,
            &fund_user_id,
            &[manager_user_id.clone(), recipient_user_id.clone()],
        )
        .await
        .unwrap();
        assert_eq!(summaries[0].sender_user_id, manager_user_id);
        assert_eq!(summaries[0].recipient_user_id, fund_user_id);
        assert_eq!(summaries[0].total_received_usd_nanos, 750_000);
        assert_eq!(summaries[0].transfer_count, 1);
        assert_eq!(summaries[1].total_received_usd_nanos, 0);
        assert_eq!(summaries[1].transfer_count, 0);
        assert!(valid_sender_user_ids(&[]).is_err());
        let too_many_senders = (0..101)
            .map(|_| Uuid::new_v4().to_string())
            .collect::<Vec<_>>();
        assert!(valid_sender_user_ids(&too_many_senders).is_err());
        let _ = std::fs::remove_file(path);
    }
}
