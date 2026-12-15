export type CctpQuote = {
  rail: string
  destination_domain: number
  amount_usdc_raw: number
  protocol_fee_bps: number
  protocol_fee_usdc_raw: number
  forward_fee_usdc_raw: number
  estimated_cctp_fee_usdc_raw: number
  max_fee_usdc_raw: number
  min_finality_threshold: number
  estimated_receive_usdc_raw: number
  min_receive_usdc_raw: number
  estimated_seconds: number
}

export type WithdrawalAvailability = {
  asset_id: string
  rail: string
  chain_id: number
  network_name: string
  asset_symbol: string
  is_cctp: boolean
  estimated_seconds: number | null
  available_amount: string
  available_usd_nanos: string
  status: "ready" | "unavailable"
  gas_sufficient: boolean | null
  observed_at: string | null
  reason: "not_configured" | "rpc_unavailable" | "insufficient_gas" | "insufficient_liquidity" | null
  cctp_quote: CctpQuote | null
  cctp_quote_error: string | null
}

export function withdrawalAmountFits(capacity: WithdrawalAvailability | undefined, assetId: string, amountNanos: number): boolean {
  if (!capacity || capacity.asset_id !== assetId || capacity.status !== "ready" || capacity.gas_sufficient !== true) return false
  if (!Number.isSafeInteger(amountNanos) || amountNanos <= 0 || amountNanos % 1000 !== 0) return false
  if (BigInt(amountNanos) > BigInt(capacity.available_usd_nanos)) return false
  if (capacity.is_cctp) {
    if (capacity.cctp_quote_error) return false
    if (!capacity.cctp_quote || capacity.cctp_quote.amount_usdc_raw !== amountNanos / 1000) return false
    if (capacity.cctp_quote.estimated_receive_usdc_raw <= 0) return false
  }
  return true
}
