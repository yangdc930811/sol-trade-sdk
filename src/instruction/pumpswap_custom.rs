//! 独立于上游 `PumpSwapInstructionBuilder` 的指令构造器。
//!
//! 买入默认走 v2 `buy_exact_quote_in_v2`：
//! 本文件**自己**完成金额计算、指令编码与账户表排布，不调用上游 `build_buy_instructions`，
//! 也不对上游产出的 v1 指令做任何事后改写。
//!
//! 设计原则（与上游彻底解耦，方便后续同步上游版本）：
//! 1. 不改上游任何文件；只新增本文件 + `instruction/mod.rs` 一行声明 + 工厂一处替换。
//! 2. 与 v2 账户表相关的纯函数（建/包 ATA、费率计算、PDA 推导、fee recipient 随机轮换）上游已 `pub`，
//!    直接复用；账户表与指令编码在本文件内重写，口径固定在这里。
//! 3. 只有「非精确 quote 买入」与「quote -> base 的卖出腿」仍委托上游 `PumpSwapInstructionBuilder`。

use anyhow::{anyhow, Result};
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signer::Signer,
};

use crate::constants::trade::trade::DEFAULT_SLIPPAGE;
use crate::instruction::pumpswap::PumpSwapInstructionBuilder;
use crate::instruction::token_account_setup::{
    push_close_wsol_if_needed, push_create_or_wrap_user_token_account,
    push_create_user_token_account,
};
use crate::instruction::utils::pumpswap::{
    accounts, fee_recipient_ata, get_protocol_extra_fee_recipient_random,
    get_user_volume_accumulator_pda,
};
use crate::trading::core::{params::PumpSwapParams, params::SwapParams, traits::InstructionBuilder};
use crate::utils::calc::pumpswap::{
    buy_quote_input_internal_with_fees, minimum_output_with_slippage,
    sell_base_input_internal_with_fees,
};

/// `buy_exact_quote_in_v2` 判别器（来自 `idl/pump_amm.json`，前 8 字节 anchor）。
const BUY_EXACT_QUOTE_IN_V2_DISCRIMINATOR: [u8; 8] = [194, 171, 28, 70, 104, 77, 91, 47];

/// `init_user_volume_accumulator` 判别器（来自 `idl/pump_amm.json`）。
const INIT_USER_VOLUME_ACCUMULATOR_DISCRIMINATOR: [u8; 8] = [94, 6, 202, 115, 255, 96, 232, 183];

/// `sell_v2` 判别器（来自 `idl/pump_amm.json`，前 8 字节 anchor）。
const SELL_V2_DISCRIMINATOR: [u8; 8] = [93, 246, 130, 60, 231, 233, 64, 178];

/// PumpSwap 指令构造器（自定义版）。
///
/// - 买入：`quote -> base`、未指定 `fixed_output_amount`、且 `use_exact_sol_amount` 为 `Some(true)`/`None`
///   时，直接产出 `buy_exact_quote_in_v2`；其余情形回落到上游。
/// - 卖出：`base -> quote` 且未指定 `fixed_output_amount` 时，直接产出 `sell_v2`；其余情形回落到上游。
#[derive(Debug, Clone, Copy, Default)]
pub struct PumpSwapInstructionCustomBuilder;

impl PumpSwapInstructionCustomBuilder {
    #[inline]
    pub const fn new() -> Self {
        Self
    }
    /// 买入：精确 quote 输入直接构造 `buy_exact_quote_in_v2`，其余情形交上游。
    pub async fn build_buy_instructions_v2(&self, params: &SwapParams) -> Result<Vec<Instruction>> {
        if let crate::trading::core::params::DexParamEnum::PumpSwapQuoteRoute(_) = &params.protocol_params
        {
            // 路由参数由上游负责多腿拆单，这里不改写。
            return PumpSwapInstructionBuilder.build_buy_instructions(params).await;
        }
        let Some(pool) = params.protocol_params.as_any().downcast_ref::<PumpSwapParams>() else {
            return Err(anyhow!("Invalid protocol params for PumpSwap"));
        };
        if params.input_amount.unwrap_or(0) == 0 {
            return Err(anyhow!("Amount cannot be zero"));
        }
        if params.fixed_output_amount == Some(0) {
            return Err(anyhow!("Fixed output amount cannot be zero"));
        }
        let quote_is_input = validate_request(params, pool)?;
        let exact_quote_in = quote_is_input
            && params.fixed_output_amount.is_none()
            && params.use_exact_sol_amount.unwrap_or(true);
        if !exact_quote_in {
            // `buy`（非精确输入）、`buy_exact_base_out`、`base -> quote` 三种形态仍由上游产出。
            return PumpSwapInstructionBuilder.build_buy_instructions(params).await;
        }
        build_exact_quote_in_v2(params, pool)
    }

    /// 卖出：`base -> quote` 直接构造 `sell_v2`，其余情形交上游。
    pub async fn build_sell_instructions_v2(&self, params: &SwapParams) -> Result<Vec<Instruction>> {
        if let crate::trading::core::params::DexParamEnum::PumpSwapQuoteRoute(_) = &params.protocol_params
        {
            // 路由参数由上游负责多腿拆单，这里不改写。
            return PumpSwapInstructionBuilder.build_sell_instructions(params).await;
        }
        let Some(pool) = params.protocol_params.as_any().downcast_ref::<PumpSwapParams>() else {
            return Err(anyhow!("Invalid protocol params for PumpSwap"));
        };
        if params.input_amount.unwrap_or(0) == 0 {
            return Err(anyhow!("Token amount must be greater than zero"));
        }
        if params.fixed_output_amount == Some(0) {
            return Err(anyhow!("Fixed output amount cannot be zero"));
        }
        if validate_request(params, pool)? {
            // quote -> base（卖出方向上的精确输出买入腿）仍由上游产出。
            return PumpSwapInstructionBuilder.build_sell_instructions(params).await;
        }
        if params.fixed_output_amount.is_some() {
            return Err(anyhow!(
                "PumpSwap exact-output sell is unsupported when the pool requires a sell instruction"
            ));
        }
        build_sell_v2(params, pool)
    }
}

#[async_trait::async_trait]
impl InstructionBuilder for PumpSwapInstructionCustomBuilder {
    async fn build_buy_instructions(&self, params: &SwapParams) -> Result<Vec<Instruction>> {
        self.build_buy_instructions_v2(params).await
    }

    async fn build_sell_instructions(&self, params: &SwapParams) -> Result<Vec<Instruction>> {
        self.build_sell_instructions_v2(params).await
    }
}
/// 与上游 `pumpswap.rs` 同名的私有校验：mint 需与池子对得上（WSOL / SOL 视为同一 mint）。
///
/// 返回 `true` 表示 `quote -> base`（买入方向）。
fn validate_request(params: &SwapParams, pool: &PumpSwapParams) -> Result<bool> {
    pool.validate_accounts()?;
    let quote_is_input = request_mint_matches_pool(params.input_mint, pool.quote_mint)
        && request_mint_matches_pool(params.output_mint, pool.base_mint);
    let base_is_input = request_mint_matches_pool(params.input_mint, pool.base_mint)
        && request_mint_matches_pool(params.output_mint, pool.quote_mint);
    if !quote_is_input && !base_is_input {
        return Err(anyhow!(
            "PumpSwap request mints do not match the supplied pool; supply a quote conversion route when the funding mint differs"
        ));
    }
    let (input_program, output_program) = if quote_is_input {
        (pool.quote_token_program, pool.base_token_program)
    } else {
        (pool.base_token_program, pool.quote_token_program)
    };
    if params.input_token_program.is_some_and(|p| p != input_program)
        || params.output_token_program.is_some_and(|p| p != output_program)
    {
        return Err(anyhow!("PumpSwap request token programs do not match the supplied pool"));
    }
    Ok(quote_is_input)
}

#[inline]
fn request_mint_matches_pool(actual: Pubkey, expected: Pubkey) -> bool {
    actual == expected
        || (expected == crate::constants::WSOL_TOKEN_ACCOUNT
            && actual == crate::constants::SOL_TOKEN_ACCOUNT)
}

/// 构造 `buy_exact_quote_in_v2` 的完整指令序列：
/// [可选] 建/包输入 ATA、[可选] 建输出 ATA、`buy_exact_quote_in_v2`、[可选] 关 WSOL ATA。
///
/// 金额口径与上游 `buy_exact_quote_in` 完全一致：
/// - `spendable_quote_in` = `params.input_amount`（精确花掉这么多 quote）；
/// - `min_base_amount_out` = `floor(预计 base 产出 * (10000 - slippage) / 10000)`。
fn build_exact_quote_in_v2(params: &SwapParams, pool: &PumpSwapParams) -> Result<Vec<Instruction>> {
    let user = params.payer.pubkey();
    let slippage = params.slippage_basis_points.unwrap_or(DEFAULT_SLIPPAGE);
    let spendable_quote_in = params.input_amount.unwrap_or(0);

    // 池子有效 quote 储备（含虚拟储备）由 params 侧校验一次，避免下游除零。
    pool.effective_quote_reserves()?;
    let result = buy_quote_input_internal_with_fees(
        spendable_quote_in,
        slippage,
        pool.pool_base_token_reserves,
        pool.pool_quote_token_reserves,
        pool.virtual_quote_reserves,
        &pool.fee_basis_points,
    )
    .map_err(anyhow::Error::msg)?;
    let min_base_amount_out = minimum_output_with_slippage(result.base, slippage);

    let user_base_token_account =
        crate::common::fast_fn::get_associated_token_address_with_program_id_fast_use_seed(
            &user,
            &pool.base_mint,
            &pool.base_token_program,
            params.open_seed_optimize,
        );
    let user_quote_token_account =
        crate::common::fast_fn::get_associated_token_address_with_program_id_fast_use_seed(
            &user,
            &pool.quote_mint,
            &pool.quote_token_program,
            params.open_seed_optimize,
        );

    let mut instructions = Vec::with_capacity(5);
    // UVA 不存在时 v2 直接 6027：先建账户再做 swap（同一笔交易内完成）。
    if pool.init_uva {
        push_init_user_volume_accumulator(&mut instructions, params);
    }

    if params.create_input_mint_ata {
        // 精确输入语义：程序只会花 spendable_quote_in，包装同样多的 quote 即可。
        push_create_or_wrap_user_token_account(
            &mut instructions,
            &user,
            &pool.quote_mint,
            &pool.quote_token_program,
            spendable_quote_in,
            params.open_seed_optimize,
        );
    }

    if params.create_output_mint_ata {
        push_create_user_token_account(
            &mut instructions,
            &user,
            &pool.base_mint,
            &pool.base_token_program,
            params.open_seed_optimize,
        );
    }

    let accounts = build_v2_swap_accounts(
        params,
        pool,
        user_base_token_account,
        user_quote_token_account,
    )?;
    instructions.push(Instruction::new_with_bytes(
        accounts::AMM_PROGRAM,
        &encode_buy_exact_quote_in_v2_data(spendable_quote_in, min_base_amount_out),
        accounts,
    ));

    if params.close_input_mint_ata {
        push_close_wsol_if_needed(&mut instructions, &user, &pool.quote_mint);
    }

    Ok(instructions)
}
/// 构造 `sell_v2` 的完整指令序列：
/// [可选] 建输出 ATA、`sell_v2`、[可选] 关 WSOL、[可选] 关 base ATA。
///
/// 金额口径与上游 `sell` 一致：
/// - `base_amount_in` = `params.input_amount`；
/// - `min_quote_amount_out` = `sell_base_input_internal_with_fees(..).min_quote`（已含滑点保护）。
fn build_sell_v2(params: &SwapParams, pool: &PumpSwapParams) -> Result<Vec<Instruction>> {
    let user = params.payer.pubkey();
    let slippage = params.slippage_basis_points.unwrap_or(DEFAULT_SLIPPAGE);
    let base_amount_in = params.input_amount.unwrap_or(0);

    pool.effective_quote_reserves()?;
    let result = sell_base_input_internal_with_fees(
        base_amount_in,
        slippage,
        pool.pool_base_token_reserves,
        pool.pool_quote_token_reserves,
        pool.virtual_quote_reserves,
        &pool.fee_basis_points,
    )
    .map_err(anyhow::Error::msg)?;
    let min_quote_amount_out = result.min_quote;

    let user_base_token_account =
        crate::common::fast_fn::get_associated_token_address_with_program_id_fast_use_seed(
            &user,
            &pool.base_mint,
            &pool.base_token_program,
            params.open_seed_optimize,
        );
    let user_quote_token_account =
        crate::common::fast_fn::get_associated_token_address_with_program_id_fast_use_seed(
            &user,
            &pool.quote_mint,
            &pool.quote_token_program,
            params.open_seed_optimize,
        );

    let mut instructions = Vec::with_capacity(5);
    // UVA 不存在时 v2 直接 6027：先建账户再做 swap（同一笔交易内完成）。
    if pool.init_uva {
        push_init_user_volume_accumulator(&mut instructions, params);
    }

    if params.create_output_mint_ata {
        push_create_user_token_account(
            &mut instructions,
            &user,
            &pool.quote_mint,
            &pool.quote_token_program,
            params.open_seed_optimize,
        );
    }

    let accounts = build_v2_swap_accounts(
        params,
        pool,
        user_base_token_account,
        user_quote_token_account,
    )?;
    instructions.push(Instruction::new_with_bytes(
        accounts::AMM_PROGRAM,
        &encode_sell_v2_data(base_amount_in, min_quote_amount_out),
        accounts,
    ));

    if params.close_output_mint_ata {
        push_close_wsol_if_needed(&mut instructions, &user, &pool.quote_mint);
    }
    if params.close_input_mint_ata {
        instructions.push(crate::common::spl_token::close_account(
            &pool.base_token_program,
            &user_base_token_account,
            &user,
            &user,
            &[&user],
        )?);
    }

    Ok(instructions)
}

/// 编码 `buy_exact_quote_in_v2` 指令数据：8 位判别器 + `spendable_quote_in` + `min_base_amount_out`。
///
/// 与 v1 `buy_exact_quote_in` 的区别：v2 **没有** `track_volume` 标志位，共 24 字节。
#[inline]
fn encode_buy_exact_quote_in_v2_data(spendable_quote_in: u64, min_base_amount_out: u64) -> [u8; 24] {
    let mut data = [0_u8; 24];
    data[..8].copy_from_slice(&BUY_EXACT_QUOTE_IN_V2_DISCRIMINATOR);
    data[8..16].copy_from_slice(&spendable_quote_in.to_le_bytes());
    data[16..24].copy_from_slice(&min_base_amount_out.to_le_bytes());
    data
}

/// 编码 `sell_v2` 指令数据：8 位判别器 + `base_amount_in` + `min_quote_amount_out`（共 24 字节）。
#[inline]
fn encode_sell_v2_data(base_amount_in: u64, min_quote_amount_out: u64) -> [u8; 24] {
    let mut data = [0_u8; 24];
    data[..8].copy_from_slice(&SELL_V2_DISCRIMINATOR);
    data[8..16].copy_from_slice(&base_amount_in.to_le_bytes());
    data[16..24].copy_from_slice(&min_quote_amount_out.to_le_bytes());
    data
}

/// 构造 `init_user_volume_accumulator`：账户表取自 `idl/pump_amm.json`
/// `[payer*, user, user_volume_accumulator*, system_program, event_authority, program]`。
///
/// 只在 `params.init_uva == true`（调用方确认 UVA 尚不存在）时插到 v2 swap 之前；
/// 账户已存在时该指令会失败并回滚整笔，判断正确性由调用方负责。
fn push_init_user_volume_accumulator(instructions: &mut Vec<Instruction>, params: &SwapParams) {
    let payer = params.payer.pubkey();
    let Some(user_volume_accumulator) = get_user_volume_accumulator_pda(&payer) else {
        return;
    };
    let metas = vec![
        AccountMeta::new(payer, true),                    // payer (signer)
        AccountMeta::new_readonly(payer, false),          // user
        AccountMeta::new(user_volume_accumulator, false), // user_volume_accumulator
        crate::constants::SYSTEM_PROGRAM_META,            // system_program
        accounts::EVENT_AUTHORITY_META,                   // event_authority
        accounts::AMM_PROGRAM_META,                       // program
    ];
    instructions.push(Instruction::new_with_bytes(
        accounts::AMM_PROGRAM,
        &INIT_USER_VOLUME_ACCUMULATOR_DISCRIMINATOR,
        metas,
    ));
}

/// `buy_exact_quote_in_v2` / `sell_v2` 共用的 17 位账户表（两指令账户布局完全一致）。
///
/// ```text
/// 0 pool*            1 user*$          2 global_config
/// 3 base_mint        4 quote_mint      5 user_base_token_account*
/// 6 user_quote_token_account*          7 pool_base_token_account*
/// 8 pool_quote_token_account*          9 base_token_program
/// 10 quote_token_program               11 system_program
/// 12 user_volume_accumulator*          13 fee_config
/// 14 buyback_fee_recipient*            15 event_authority
/// 16 program                         （* 可写，$ 签名）
/// ```
///
/// 第 14 位是该钱包在 quote_mint 下的 canonical quote ATA，不是钱包本身：
/// 官方 pump-swap-sdk 写的就是 getAssociatedTokenAddressSync(quoteMint, buyback, true, quoteTokenProgram)，
/// 传裸钱包地址链上报 AccountTypeNotSupported(6027)。
fn build_v2_swap_accounts(
    params: &SwapParams,
    pool: &PumpSwapParams,
    user_base_token_account: Pubkey,
    user_quote_token_account: Pubkey,
) -> Result<Vec<AccountMeta>> {
    let user = params.payer.pubkey();
    let user_volume_accumulator = get_user_volume_accumulator_pda(&user)
        .ok_or_else(|| anyhow!("user_volume_accumulator PDA derivation failed"))?;
    // 第 14 位要的是该钱包在 quote_mint 下的 canonical quote ATA，不是钱包本身（传钱包地址链上报 6027）。
    let buyback_wallet = pool
        .protocol_extra_fee_recipient_override
        .unwrap_or_else(get_protocol_extra_fee_recipient_random);
    let buyback_fee_recipient =
        fee_recipient_ata(buyback_wallet, pool.quote_mint, pool.quote_token_program);
    Ok(vec![
        AccountMeta::new(pool.pool, false),                        // 0 pool
        AccountMeta::new(user, true),                             // 1 user (signer)
        accounts::GLOBAL_ACCOUNT_META,                            // 2 global_config
        AccountMeta::new_readonly(pool.base_mint, false),         // 3 base_mint
        AccountMeta::new_readonly(pool.quote_mint, false),        // 4 quote_mint
        AccountMeta::new(user_base_token_account, false),         // 5 user_base_token_account
        AccountMeta::new(user_quote_token_account, false),        // 6 user_quote_token_account
        AccountMeta::new(pool.pool_base_token_account, false),    // 7 pool_base_token_account
        AccountMeta::new(pool.pool_quote_token_account, false),   // 8 pool_quote_token_account
        AccountMeta::new_readonly(pool.base_token_program, false), // 9 base_token_program
        AccountMeta::new_readonly(pool.quote_token_program, false), // 10 quote_token_program
        crate::constants::SYSTEM_PROGRAM_META,                    // 11 system_program
        AccountMeta::new(user_volume_accumulator, false),         // 12 user_volume_accumulator
        accounts::FEE_CONFIG_META,                                // 13 fee_config
        AccountMeta::new(buyback_fee_recipient, false),           // 14 buyback_fee_recipient
        accounts::EVENT_AUTHORITY_META,                           // 15 event_authority
        accounts::AMM_PROGRAM_META,                               // 16 program
    ])
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::GasFeeStrategy;
    use crate::common::types::TradeTransactionVersion;
    use crate::instruction::utils::pumpswap::{
        coin_creator_vault_ata, coin_creator_vault_authority,
    };
    use crate::trading::core::params::DexParamEnum;
    use solana_sdk::signature::Keypair;
    use std::sync::Arc;

    fn pk(seed: u8) -> Pubkey {
        Pubkey::new_from_array([seed; 32])
    }

    fn pumpswap_params() -> PumpSwapParams {
        let coin_creator = pk(8);
        let quote_mint = crate::constants::WSOL_TOKEN_ACCOUNT;
        let quote_token_program = crate::constants::TOKEN_PROGRAM;
        let mut params = PumpSwapParams::new(
            pk(1),                   // pool
            pk(2),                   // base_mint
            quote_mint,              // quote_mint
            pk(3),                   // pool_base_token_account
            pk(4),                   // pool_quote_token_account
            1_000_000_000,           // pool_base_token_reserves
            2_000_000_000,           // pool_quote_token_reserves
            0,                       // virtual_quote_reserves
            coin_creator_vault_ata(coin_creator, quote_mint, quote_token_program),
            coin_creator_vault_authority(coin_creator),
            crate::constants::TOKEN_PROGRAM, // base_token_program
            quote_token_program,             // quote_token_program
            pk(7),                   // fee_recipient（v2 不使用）
            coin_creator,
            false,                   // is_cashback_coin
            0,                       // cashback_fee_basis_points
        );
        // 固定 fee recipient，避免随机轮换导致的断言漂移。
        params.protocol_fee_recipient_override = Some(pk(10));
        params.protocol_extra_fee_recipient_override = Some(pk(11));
        params
    }

    fn swap_params(payer: Arc<Keypair>) -> SwapParams {
        SwapParams {
            rpc: None,
            payer,
            trade_type: crate::swqos::TradeType::Buy,
            input_mint: crate::constants::WSOL_TOKEN_ACCOUNT,
            input_token_program: None,
            output_mint: pk(2),
            output_token_program: None,
            input_amount: Some(100_000_000),
            slippage_basis_points: Some(100),
            address_lookup_table_accounts: Vec::new(),
            recent_blockhash: None,
            wait_tx_confirmed: false,
            protocol_params: DexParamEnum::PumpSwap(pumpswap_params()),
            open_seed_optimize: false,
            swqos_clients: Arc::new(Vec::new()),
            middleware_manager: None,
            durable_nonce: None,
            with_tip: false,
            create_input_mint_ata: false,
            close_input_mint_ata: false,
            create_output_mint_ata: false,
            close_output_mint_ata: false,
            fixed_output_amount: None,
            gas_fee_strategy: GasFeeStrategy::new(),
            simulate: false,
            log_enabled: false,
            wait_for_all_submits: false,
            use_dedicated_sender_threads: false,
            sender_thread_cores: None,
            max_sender_concurrency: 1,
            effective_core_ids: Arc::new(Vec::new()),
            check_min_tip: false,
            transaction_version: TradeTransactionVersion::V0,
            grpc_recv_us: None,
            use_exact_sol_amount: Some(true),
        }
    }

    fn find_swap_ix(ixs: &[Instruction]) -> &Instruction {
        ixs.iter()
            .find(|ix| {
                ix.program_id == accounts::AMM_PROGRAM
                    && ix.data != INIT_USER_VOLUME_ACCUMULATOR_DISCRIMINATOR
            })
            .expect("swap instruction present")
    }

    #[tokio::test]
    async fn init_uva_prepends_init_instruction_when_requested() {
        let payer = Arc::new(Keypair::new());
        let params = swap_params(Arc::clone(&payer));
        let plain = PumpSwapInstructionCustomBuilder
            .build_buy_instructions_v2(&params)
            .await
            .expect("build plain buy");
        assert!(plain.iter().all(|ix| ix.data != INIT_USER_VOLUME_ACCUMULATOR_DISCRIMINATOR));

        let mut with_init = params.clone();
        with_init.protocol_params = DexParamEnum::PumpSwap(pumpswap_params().with_init_uva(true));
        let ixs = PumpSwapInstructionCustomBuilder
            .build_buy_instructions_v2(&with_init)
            .await
            .expect("build buy with init");

        let first = ixs.first().expect("init + swap");
        assert_eq!(first.program_id, accounts::AMM_PROGRAM);
        assert_eq!(first.data, INIT_USER_VOLUME_ACCUMULATOR_DISCRIMINATOR);
        assert_eq!(first.accounts.len(), 6);
        assert_eq!(first.accounts[0].pubkey, payer.pubkey());
        assert!(first.accounts[0].is_signer);
        assert_eq!(
            first.accounts[2].pubkey,
            get_user_volume_accumulator_pda(&payer.pubkey()).unwrap()
        );
        let swap_ix = find_swap_ix(&ixs);
        assert_eq!(&swap_ix.data[..8], &BUY_EXACT_QUOTE_IN_V2_DISCRIMINATOR);
    }

    #[test]
    fn encodes_v2_twenty_four_bytes() {
        let data = encode_buy_exact_quote_in_v2_data(1_234, 5_678);
        assert_eq!(data.len(), 24);
        assert_eq!(&data[..8], &BUY_EXACT_QUOTE_IN_V2_DISCRIMINATOR);
        assert_eq!(u64::from_le_bytes(data[8..16].try_into().unwrap()), 1_234);
        assert_eq!(u64::from_le_bytes(data[16..24].try_into().unwrap()), 5_678);
    }

    #[test]
    fn encodes_sell_v2_twenty_four_bytes() {
        let data = encode_sell_v2_data(7_654, 3_210);
        assert_eq!(data.len(), 24);
        assert_eq!(&data[..8], &SELL_V2_DISCRIMINATOR);
        assert_eq!(u64::from_le_bytes(data[8..16].try_into().unwrap()), 7_654);
        assert_eq!(u64::from_le_bytes(data[16..24].try_into().unwrap()), 3_210);
    }

    #[tokio::test]
    async fn buy_builds_exact_quote_in_v2_directly() {
        let params = swap_params(Arc::new(Keypair::new()));
        let ixs = PumpSwapInstructionCustomBuilder
            .build_buy_instructions_v2(&params)
            .await
            .expect("build buy v2");
        let swap_ix = find_swap_ix(&ixs);
        assert_eq!(&swap_ix.data[..8], &BUY_EXACT_QUOTE_IN_V2_DISCRIMINATOR);
        assert_eq!(swap_ix.data.len(), 24);
        assert_eq!(swap_ix.accounts.len(), 17);
        // buyback_fee_recipient 位于第 14 位，必须是 GlobalConfig 授权地址（此处用覆盖值）。
        let expected = fee_recipient_ata(
            pk(11),
            crate::constants::WSOL_TOKEN_ACCOUNT,
            crate::constants::TOKEN_PROGRAM,
        );
        assert_ne!(expected, pk(11));
        assert_eq!(swap_ix.accounts[14].pubkey, expected);
    }

    #[tokio::test]
    async fn sell_builds_sell_v2_directly() {
        let mut params = swap_params(Arc::new(Keypair::new()));
        params.input_mint = pk(2);
        params.output_mint = crate::constants::WSOL_TOKEN_ACCOUNT;
        let ixs = PumpSwapInstructionCustomBuilder
            .build_sell_instructions_v2(&params)
            .await
            .expect("build sell v2");
        let swap_ix = find_swap_ix(&ixs);
        assert_eq!(&swap_ix.data[..8], &SELL_V2_DISCRIMINATOR);
        assert_eq!(swap_ix.data.len(), 24);
        assert_eq!(swap_ix.accounts.len(), 17);
    }

    #[tokio::test]
    async fn non_exact_buy_falls_back_to_upstream() {
        let mut params = swap_params(Arc::new(Keypair::new()));
        params.fixed_output_amount = Some(1_000);
        let ixs = PumpSwapInstructionCustomBuilder
            .build_buy_instructions_v2(&params)
            .await
            .expect("build buy upstream");
        let swap_ix = find_swap_ix(&ixs);
        assert_ne!(&swap_ix.data[..8], &BUY_EXACT_QUOTE_IN_V2_DISCRIMINATOR);
    }

    #[test]
    fn sol_mint_matches_wsol_pool() {
        assert!(request_mint_matches_pool(
            crate::constants::SOL_TOKEN_ACCOUNT,
            crate::constants::WSOL_TOKEN_ACCOUNT
        ));
        assert!(request_mint_matches_pool(
            crate::constants::WSOL_TOKEN_ACCOUNT,
            crate::constants::WSOL_TOKEN_ACCOUNT
        ));
        assert!(!request_mint_matches_pool(
            pk(9),
            crate::constants::WSOL_TOKEN_ACCOUNT
        ));
    }
}