import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withdrawalAmountFits } from '../src/lib/withdrawal-availability.ts';

const baseReady = {
  asset_id: '8453-USDC',
  rail: 'base-usdc',
  is_cctp: false,
  status: 'ready',
  gas_sufficient: true,
  available_usd_nanos: '1000000000000',
  cctp_quote: null,
  cctp_quote_error: null,
};

const arbReady = {
  asset_id: '42161-USDC',
  rail: 'arb-usdc',
  is_cctp: true,
  status: 'ready',
  gas_sufficient: true,
  available_usd_nanos: '1000000000000',
  cctp_quote: {
    rail: 'arb-usdc',
    amount_usdc_raw: 10000000,
    estimated_cctp_fee_usdc_raw: 250000,
    estimated_receive_usdc_raw: 9750000,
    min_receive_usdc_raw: 9700000,
    estimated_seconds: 20,
  },
  cctp_quote_error: null,
};

test('gates exact 6-decimal USDC capacity on Base', () => {
  assert.equal(withdrawalAmountFits(baseReady, '8453-USDC', 1000000000000), true);
  assert.equal(withdrawalAmountFits(baseReady, '8453-USDC', 1000000001000), false);
  assert.equal(withdrawalAmountFits(baseReady, '8453-USDC', 1000000000001), false);
  assert.equal(withdrawalAmountFits(baseReady, '8453-USDC', 1000), true);
  assert.equal(withdrawalAmountFits(baseReady, '8453-USDC', 1), false);
});

test('requires matching valid CCTP quote for cross-chain USDC withdrawals', () => {
  assert.equal(withdrawalAmountFits(arbReady, '42161-USDC', 10000000000), true);
  assert.equal(withdrawalAmountFits(arbReady, '42161-USDC', 20000000000), false);
  assert.equal(withdrawalAmountFits({ ...arbReady, cctp_quote: null }, '42161-USDC', 10000000000), false);
  assert.equal(withdrawalAmountFits({ ...arbReady, cctp_quote_error: 'amount_too_small' }, '42161-USDC', 10000000000), false);
});

test('unavailable, loading, zero amount, no gas, and mismatched asset cannot submit', () => {
  assert.equal(withdrawalAmountFits(undefined, '8453-USDC', 1000000000), false);
  assert.equal(withdrawalAmountFits(baseReady, '42161-USDC', 1000000000), false);
  assert.equal(withdrawalAmountFits(baseReady, '8453-USDC', 0), false);
  assert.equal(withdrawalAmountFits({ ...baseReady, gas_sufficient: false }, '8453-USDC', 1000000000), false);
  assert.equal(withdrawalAmountFits({ ...baseReady, status: 'unavailable' }, '8453-USDC', 1000000000), false);
});
