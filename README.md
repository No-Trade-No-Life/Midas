# Midas

**Midas** is a mobile-first, USD-denominated payment infrastructure backed by **BaseVault** for keyless native Circle USDC settlement.

## What Midas includes

- Rust/Axum API with SQLite **WAL** persistence and zero custody private keys in Midas.
- Exact USD nanodollar ledger (`amount_usd_nanos` / `balance_delta_usd_nanos`, plus a running `pre_balance_usd_nanos` / `post_balance_usd_nanos` chain on every entry so balance reads stay O(1)).
- **BaseVault settlement**:
  - One deterministic, keyless CREATE2 EVM deposit address per human user (`GET /api/wallet-addresses/me`), shared across enabled native Circle USDC deposit chains (Base, Arbitrum One, OP Mainnet, Polygon PoS).
  - Monotonic cumulative watermark deposit sync (`POST /api/deposits/sync`, plus automatic 60-second background sync) that atomically credits exact `delta_raw * 1,000` USD nanodollars with zero double-credit risk.
  - Direct Base USDC withdrawals (0 fee, ~4s) and cross-chain Circle CCTP v2 + Forwarding Service USDC withdrawals (Arbitrum One, OP Mainnet, Polygon PoS, Ethereum, Avalanche C-Chain) with transparent live Iris quotes (`GET /api/withdrawal-availability`) where Circle's fee is deducted from the user's received USDC amount (0% Midas markup).
  - End-to-end idempotent withdrawal execution keyed by Midas `withdrawal.id` with automatic 10-second background status finalization and Root refresh/retry.
- One-time `app_meta.root_user_id` bootstrap plus root-managed BaseVault URL and input-only API key stored in SQLite `app_meta` (never echoed back by read APIs).
- Root BaseVault Reserve & Solvency console comparing live BaseVault on-chain USDC reserves (Base hot pool + Cold treasury + hot float cap/target + conservation delta) directly against total Midas user USD liabilities, with one-click relayer tick and hot/cold rebalance triggers.
- Atomic internal USD transfers, root-managed `fund` accounts (`X-Api-Key` with Keccak-256 hashing) and inbound transfer summaries, root signed USD adjustments, per-asset withdrawal target address book, and automatic-payment agreements (single charges, atomic 500-item charge batches, ledger-only payouts).
- Auth Mini JWT verification and React `AuthMiniProvider`, Linkit identity surfaces (`LinkitUserPicker`, `LinkitUserInfo`), and `@zccz14/ux` `AppLayout` shell with bilingual EN/ZH UI.

## Local development

Midas has no runtime environment-variable configuration. It binds its API to `127.0.0.1:8787`, uses the platform local-data directory on macOS and `/var/lib/midas` on Linux, and reads root-managed settings from SQLite.

```bash
pnpm --dir web install --frozen-lockfile
pnpm --dir web run build
cargo run
```

## Verification

```bash
pnpm --dir web run test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sutra check
```
