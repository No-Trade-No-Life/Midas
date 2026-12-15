# Midas Product Context

## Product

Midas is No Trade No Life's USD-denominated payment infrastructure. Authenticated human users and application-owned fund accounts hold one exact USD nanodollar ledger balance that can be funded with native Circle USDC through BaseVault, transferred atomically between Midas accounts, charged/refunded through authorized payment agreements, and withdrawn as native Circle USDC on Base (0 fee) or cross-chain via Circle CCTP v2.

## Settlement model (BaseVault)

- **Keyless deposits**: Each human user's unified EVM deposit address is derived offline by BaseVault via CREATE2 from `slot_id = user_id`. Midas never generates, holds, or signs with EVM private keys.
- **Monotonic watermark crediting**: Syncing a user's deposit slot (`POST /api/deposits/sync` or background sync) reads per-chain cumulative USDC totals from BaseVault and atomically credits only positive deltas above Midas's persisted `basevault_deposit_slots.credited_cumulative_usdc_raw`.
- **Native Circle USDC only**: Self-serve deposits accept native Circle USDC on BaseVault's enabled deposit rails (Base, Arbitrum One, OP Mainnet, Polygon PoS; Ethereum deposit disabled by default). Self-serve withdrawals settle native Circle USDC on Base (0 fee) or via Circle CCTP v2 + Forwarding Service to Arbitrum One, OP Mainnet, Polygon PoS, Ethereum, and Avalanche C-Chain. Cross-chain Circle CCTP fees are transparently quoted from Iris and deducted from the user's received amount (0% Midas markup).
- **Hot/cold treasury isolation**: BaseVault enforces hot-float caps (`HOT_FLOAT_MAX_RAW` / `HOT_FLOAT_TARGET_RAW`) with automatic drain to an offline cold treasury, while Root can inspect Midas liabilities vs. BaseVault on-chain reserves side-by-side and post audited manual USD adjustments (`POST /api/admin/adjustments`) when handling off-band cold-wallet settlements.

## Trust and operational boundary

- Midas stores zero EVM private keys. Root configures only the BaseVault instance URL and an input-only Bearer API key in SQLite `app_meta`.
- Fund accounts (`kind = fund`) reuse the same USD ledger and internal transfer/withdrawal APIs via `X-Api-Key` (Keccak-256 hashed) without having deposit wallets or Auth Mini sign-in identities.
- Historical SQLite records (legacy USDT/BSC deposits and withdrawals) remain intact and readable in immutable ledger history.
