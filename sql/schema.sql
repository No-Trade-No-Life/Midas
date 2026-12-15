PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS app_meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS users (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL DEFAULT 'human' CHECK (kind IN ('human', 'fund')),
  name TEXT,
  manager_user_id TEXT REFERENCES users(id),
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled')),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS fund_user_api_keys (
  user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  api_key_hash TEXT NOT NULL UNIQUE,
  api_key_prefix TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  rotated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS evm_networks (
  chain_id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  rpc_url TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS supported_assets (
  id TEXT PRIMARY KEY,
  chain_id INTEGER NOT NULL REFERENCES evm_networks(chain_id),
  symbol TEXT NOT NULL CHECK (symbol IN ('USDC', 'USDT')),
  contract_address TEXT NOT NULL,
  token_decimals INTEGER NOT NULL CHECK (token_decimals BETWEEN 6 AND 18),
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  UNIQUE(chain_id, contract_address),
  UNIQUE(chain_id, symbol)
);

-- Retained for historical deposit foreign-key integrity on existing databases.
CREATE TABLE IF NOT EXISTS wallet_addresses (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id),
  chain_id INTEGER NOT NULL REFERENCES evm_networks(chain_id),
  address TEXT NOT NULL,
  custody_status TEXT NOT NULL DEFAULT 'configured' CHECK (custody_status = 'configured'),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(chain_id, address),
  UNIQUE(user_id)
);

-- Legacy table retained for non-destructive upgrades; BaseVault settlement never
-- generates or stores private keys in Midas.
CREATE TABLE IF NOT EXISTS wallet_private_keys (
  wallet_address_id TEXT PRIMARY KEY REFERENCES wallet_addresses(id) ON DELETE CASCADE,
  private_key TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- BaseVault keyless CREATE2 unified deposit address cached per human user.
CREATE TABLE IF NOT EXISTS basevault_deposit_wallets (
  user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  slot_id TEXT NOT NULL UNIQUE,
  deposit_address TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- Monotonic per-(user, rail) USDC raw deposit watermark credited in Midas.
CREATE TABLE IF NOT EXISTS basevault_deposit_slots (
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  rail TEXT NOT NULL,
  slot_id TEXT NOT NULL,
  deposit_address TEXT NOT NULL,
  credited_cumulative_usdc_raw INTEGER NOT NULL DEFAULT 0 CHECK (credited_cumulative_usdc_raw >= 0),
  swept_usdc_raw INTEGER NOT NULL DEFAULT 0 CHECK (swept_usdc_raw >= 0),
  unswept_usdc_raw INTEGER NOT NULL DEFAULT 0 CHECK (unswept_usdc_raw >= 0),
  last_synced_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  PRIMARY KEY(user_id, rail)
);

CREATE INDEX IF NOT EXISTS basevault_deposit_slots_user_idx
  ON basevault_deposit_slots(user_id);

CREATE TABLE IF NOT EXISTS ledger_entries (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id),
  kind TEXT NOT NULL CHECK (kind IN ('deposit', 'withdrawal', 'transfer_in', 'transfer_out', 'adjustment')),
  status TEXT NOT NULL CHECK (status IN ('pending', 'posted', 'rejected', 'disabled')),
  asset_id TEXT REFERENCES supported_assets(id),
  amount_usd_nanos INTEGER NOT NULL,
  balance_delta_usd_nanos INTEGER NOT NULL,
  pre_balance_usd_nanos INTEGER,
  post_balance_usd_nanos INTEGER,
  counterparty_user_id TEXT REFERENCES users(id),
  external_reference TEXT UNIQUE,
  note TEXT,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  posted_at TEXT,
  CHECK (amount_usd_nanos >= 0)
);

CREATE INDEX IF NOT EXISTS ledger_entries_user_created_idx
  ON ledger_entries(user_id, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS ledger_entries_user_idx
  ON ledger_entries(user_id);
CREATE INDEX IF NOT EXISTS ledger_entries_released_idx
  ON ledger_entries(user_id) WHERE status IN ('rejected', 'disabled');

CREATE TABLE IF NOT EXISTS payment_operations (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id),
  kind TEXT NOT NULL CHECK (kind IN ('deposit', 'transfer', 'withdrawal')),
  idempotency_key TEXT NOT NULL,
  resource_id TEXT,
  status TEXT NOT NULL CHECK (status IN ('accepted', 'submitted', 'completed', 'failed')),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(user_id, kind, idempotency_key)
);

-- Retained for historical deposit rows on upgraded databases.
CREATE TABLE IF NOT EXISTS deposits (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id),
  wallet_address_id TEXT NOT NULL REFERENCES wallet_addresses(id),
  asset_id TEXT NOT NULL REFERENCES supported_assets(id),
  ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  transaction_hash TEXT NOT NULL,
  log_index INTEGER NOT NULL,
  raw_amount TEXT NOT NULL,
  sweep_status TEXT NOT NULL CHECK (sweep_status IN ('queued', 'submitted', 'swept', 'awaiting_configuration', 'failed')),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(asset_id, transaction_hash, log_index)
);

CREATE TABLE IF NOT EXISTS internal_transfers (
  id TEXT PRIMARY KEY,
  sender_user_id TEXT NOT NULL REFERENCES users(id),
  recipient_user_id TEXT NOT NULL REFERENCES users(id),
  amount_usd_nanos INTEGER NOT NULL CHECK (amount_usd_nanos > 0),
  sender_ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  recipient_ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS adjustments (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id),
  operator_user_id TEXT NOT NULL,
  ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS address_book_entries (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id),
  chain_id INTEGER NOT NULL REFERENCES evm_networks(chain_id),
  label TEXT NOT NULL,
  address TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(user_id, chain_id, address)
);

CREATE TABLE IF NOT EXISTS withdrawal_target_notes (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id),
  asset_id TEXT NOT NULL REFERENCES supported_assets(id),
  address TEXT NOT NULL,
  label TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(user_id, asset_id, address)
);

CREATE TABLE IF NOT EXISTS payment_agreements (
  id TEXT PRIMARY KEY,
  owner_user_id TEXT NOT NULL REFERENCES users(id),
  name TEXT NOT NULL,
  api_key_hash TEXT NOT NULL UNIQUE,
  api_key_prefix TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS payment_agreement_bindings (
  agreement_id TEXT NOT NULL REFERENCES payment_agreements(id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES users(id),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  PRIMARY KEY(agreement_id, user_id)
);

CREATE TABLE IF NOT EXISTS payment_agreement_charge_batches (
  id TEXT PRIMARY KEY,
  agreement_id TEXT NOT NULL REFERENCES payment_agreements(id),
  idempotency_key TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(agreement_id, idempotency_key)
);

CREATE TABLE IF NOT EXISTS payment_agreement_charges (
  id TEXT PRIMARY KEY,
  agreement_id TEXT NOT NULL REFERENCES payment_agreements(id),
  payer_user_id TEXT NOT NULL REFERENCES users(id),
  amount_usd_nanos INTEGER NOT NULL CHECK (amount_usd_nanos > 0),
  payer_ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  owner_ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  idempotency_key TEXT NOT NULL,
  batch_id TEXT REFERENCES payment_agreement_charge_batches(id),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(agreement_id, idempotency_key)
);

CREATE INDEX IF NOT EXISTS payment_agreement_charge_batches_agreement_created_idx
  ON payment_agreement_charge_batches(agreement_id, created_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS payment_agreement_payouts (
  id TEXT PRIMARY KEY,
  agreement_id TEXT NOT NULL REFERENCES payment_agreements(id),
  recipient_user_id TEXT NOT NULL REFERENCES users(id),
  amount_usd_nanos INTEGER NOT NULL CHECK (amount_usd_nanos > 0),
  owner_ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  recipient_ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  idempotency_key TEXT NOT NULL,
  reference TEXT,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  UNIQUE(agreement_id, idempotency_key)
);

CREATE TABLE IF NOT EXISTS withdrawals (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id),
  asset_id TEXT NOT NULL REFERENCES supported_assets(id),
  ledger_entry_id TEXT NOT NULL UNIQUE REFERENCES ledger_entries(id),
  address_book_entry_id TEXT REFERENCES address_book_entries(id),
  destination_address TEXT NOT NULL,
  amount_usd_nanos INTEGER NOT NULL CHECK (amount_usd_nanos > 0),
  transaction_hash TEXT,
  signed_transaction TEXT,
  gas_reservation_wei TEXT,
  basevault_rail TEXT,
  basevault_status TEXT,
  cctp_dest_tx_hash TEXT,
  cctp_forward_state TEXT,
  cctp_estimated_fee_usdc_raw INTEGER,
  cctp_estimated_receive_usdc_raw INTEGER,
  basevault_voucher_json TEXT,
  last_error TEXT,
  status TEXT NOT NULL CHECK (status IN ('awaiting_signer', 'submitted', 'completed', 'failed')),
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS deposits_user_created_idx
  ON deposits(user_id, created_at DESC, id DESC);
CREATE UNIQUE INDEX IF NOT EXISTS deposits_transaction_hash_unique_idx
  ON deposits(transaction_hash);
CREATE INDEX IF NOT EXISTS withdrawals_user_created_idx
  ON withdrawals(user_id, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS address_book_entries_user_chain_idx
  ON address_book_entries(user_id, chain_id, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS withdrawal_target_notes_user_asset_idx
  ON withdrawal_target_notes(user_id, asset_id, updated_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS payment_agreements_owner_created_idx
  ON payment_agreements(owner_user_id, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS payment_agreement_bindings_user_created_idx
  ON payment_agreement_bindings(user_id, created_at DESC, agreement_id);
CREATE INDEX IF NOT EXISTS payment_agreement_payouts_recipient_created_idx
  ON payment_agreement_payouts(recipient_user_id, created_at DESC, id DESC);
