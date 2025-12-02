#![allow(unexpected_cfgs)]

use borsh::{BorshDeserialize, BorshSerialize};
use solana_program::{
    account_info::{next_account_info, AccountInfo},
    clock::Clock,
    entrypoint,
    entrypoint::ProgramResult,
    msg,
    program::{invoke, invoke_signed},
    program_error::ProgramError,
    pubkey::Pubkey,
    system_instruction,
    system_program,
    sysvar::Sysvar,
    native_token::LAMPORTS_PER_SOL
};
use spl_token::{
    instruction::transfer as spl_transfer,
};

use chainlink_solana as chainlink;

const PRICE_DECIMALS: u32 = 8;
const TOKENS_PER_ONDRIX: u64 = 1_000_000_000;
const TOKEN_PRICE_USD: u64 = 180_000; // $0.18 per token
const USD_PER_MICRO_USD: u128 = 1_000_000;
const MIN_PURCHASE_LAMPORTS: u64 = 10_000_000; // 0.01 SOL minimum
const MAX_PRICE_AGE_SECONDS: i64 = 300; // 5 minutes for mainnet

const CHAINLINK_PROGRAM_ID: Pubkey = Pubkey::new_from_array([
    241, 75, 246, 90, 213, 107, 210, 186, 113, 94, 69, 116, 44, 35, 31, 39, 214, 54, 33, 207, 91, 119, 143, 55, 193, 162, 72, 149, 29, 23, 86, 2
]);

const DEVNET_FEED: Pubkey = Pubkey::new_from_array([
    120, 245, 122, 225, 25, 94, 140, 73, 122, 139, 224, 84, 173, 82, 173, 244, 200, 151, 111, 132, 54, 115, 35, 9, 226, 42, 247, 6, 119, 36, 173, 150
]);

const MAINNET_FEED: Pubkey = Pubkey::new_from_array([
    167, 140, 30, 242, 193, 23, 166, 75, 154, 50, 51, 139, 60, 250, 7, 100, 232, 71, 190, 42, 248, 150, 252, 63, 70, 124, 227, 72, 107, 215, 33, 103
]);

#[derive(BorshSerialize, BorshDeserialize)]
pub struct SaleState {
    pub owner: Pubkey,
    pub treasury: Pubkey,
    pub token_vault_bump: u8,
    pub sol_vault_bump: u8,
    pub total_collected: u64,
}


impl SaleState {
    const LEN: usize = 32 + 32 + 1 + 1 + 8; // owner + treasury + 2 bumps + u64
}

pub enum OndrixError {
    InvalidAmount,
    Overflow,
    Unauthorized,
    InvalidPriceFeed,
    StalePriceFeed,
    InvalidAccountOwner,
    InvalidProgramAccount,
}

impl From<OndrixError> for ProgramError {                                                                                                                                   
    fn from(e: OndrixError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

entrypoint!(process_instruction);

fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    match instruction_data[0] {
        0 => initialize(program_id, accounts),
        1 => {
            let sol_amount = u64::from_le_bytes(
                instruction_data[1..9]
                    .try_into()
                    .map_err(|_| ProgramError::InvalidInstructionData)?,
            );
            buy_ondrx(program_id, accounts, sol_amount)
        }
        2 => withdraw(program_id, accounts),
        3 => get_token_rate(accounts),
        4 => transfer_ownership(program_id, accounts),
        5 => {
            let token_amount = u64::from_le_bytes(
                instruction_data[1..9]
                    .try_into()
                    .map_err(|_| ProgramError::InvalidInstructionData)?,
            );
            withdraw_tokens(program_id, accounts, token_amount)
        }
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

fn initialize(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let accounts_iter = &mut accounts.iter();
    let sale_account = next_account_info(accounts_iter)?;
    let owner = next_account_info(accounts_iter)?;
    let treasury = next_account_info(accounts_iter)?; // Treasury wallet for withdrawals
    let token_vault_authority = next_account_info(accounts_iter)?;
    let sol_vault = next_account_info(accounts_iter)?;

    if !owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    // Validate sale_account is owned by this program
    if sale_account.owner != program_id {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // SECURITY: Prevent re-initialization
    // Check if account is already initialized by checking if any byte is non-zero
    let account_data = sale_account.try_borrow_data()?;
    if account_data.iter().any(|&byte| byte != 0) {
        msg!("Contract already initialized - cannot re-initialize");
        return Err(ProgramError::AccountAlreadyInitialized);
    }
    drop(account_data); // Release borrow before writing

    let (expected_token_auth, token_bump) =
        Pubkey::find_program_address(&[b"token_vault", sale_account.key.as_ref()], program_id);
    if expected_token_auth != *token_vault_authority.key {
        return Err(OndrixError::Unauthorized.into());
    }

    let (expected_sol_vault, sol_bump) =
        Pubkey::find_program_address(&[b"sol_vault", sale_account.key.as_ref()], program_id);
    if expected_sol_vault != *sol_vault.key {
        return Err(OndrixError::Unauthorized.into());
    }

    SaleState {
        owner: *owner.key,
        treasury: *treasury.key, // Store treasury address
        token_vault_bump: token_bump,
        sol_vault_bump: sol_bump,
        total_collected: 0,
    }
    .serialize(&mut &mut sale_account.data.borrow_mut()[..])?;

    Ok(())
}


#[inline]
fn calculate_tokens(price: i128, sol_lamports: u64) -> Result<u64, OndrixError> {
    let numerator = (sol_lamports as u128)
        .checked_mul(price as u128)
        .and_then(|v| v.checked_mul(TOKENS_PER_ONDRIX as u128))
        .and_then(|v| v.checked_mul(USD_PER_MICRO_USD))
        .ok_or(OndrixError::Overflow)?;

    let denominator = (LAMPORTS_PER_SOL as u128)
        .checked_mul(10u128.pow(PRICE_DECIMALS))
        .and_then(|v| v.checked_mul(TOKEN_PRICE_USD as u128))
        .ok_or(OndrixError::Overflow)?;

    numerator
        .checked_div(denominator)
        .map(|v| v as u64)
        .ok_or(OndrixError::Overflow)
}

fn buy_ondrx(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    sol_amount: u64,
) -> ProgramResult {
    if sol_amount < MIN_PURCHASE_LAMPORTS {
        return Err(OndrixError::InvalidAmount.into());
    }

    let accounts_iter = &mut accounts.iter();
    let sale_account = next_account_info(accounts_iter)?;
    let token_vault_authority = next_account_info(accounts_iter)?;
    let token_vault = next_account_info(accounts_iter)?;
    let buyer_token_account = next_account_info(accounts_iter)?;
    let sol_vault = next_account_info(accounts_iter)?;
    let buyer = next_account_info(accounts_iter)?;
    let token_program = next_account_info(accounts_iter)?;
    let system_program = next_account_info(accounts_iter)?;
    let price_feed_account = next_account_info(accounts_iter)?;
    let chainlink_program = next_account_info(accounts_iter)?;

    if !buyer.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    // Validate sale_account is owned by this program
    if sale_account.owner != program_id {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    let mut sale_state = SaleState::deserialize(&mut &sale_account.data.borrow()[..])?;

    // Validate token_vault_authority PDA
    let (expected_token_auth, _) = Pubkey::find_program_address(&[b"token_vault", sale_account.key.as_ref()], program_id);
    if token_vault_authority.key != &expected_token_auth {
        return Err(OndrixError::Unauthorized.into());
    }

    // Validate sol_vault PDA
    let (expected_sol_vault, _) = Pubkey::find_program_address(&[b"sol_vault", sale_account.key.as_ref()], program_id);
    if sol_vault.key != &expected_sol_vault {
        return Err(OndrixError::Unauthorized.into());
    }

    // Validate system_program FIRST
    if system_program.key != &system_program::id() {
        return Err(OndrixError::InvalidProgramAccount.into());
    }

    // Validate token_program
    if token_program.key != &spl_token::id() {
        return Err(OndrixError::InvalidProgramAccount.into());
    }

    // Validate token_vault is owned by SPL Token program
    if token_vault.owner != &spl_token::id() {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // Validate buyer_token_account is owned by SPL Token program
    if buyer_token_account.owner != &spl_token::id() {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // SECURITY: Validate token mints match
    // Parse token_vault account to verify mint
    let vault_data = token_vault.try_borrow_data()?;
    if vault_data.len() < 165 {
        return Err(ProgramError::InvalidAccountData);
    }
    // Mint is at offset 0-32 in SPL Token account
    let vault_mint = Pubkey::new_from_array(
        vault_data[0..32].try_into()
            .map_err(|_| ProgramError::InvalidAccountData)?
    );

    // Parse buyer_token_account to verify mint and owner
    let buyer_token_data = buyer_token_account.try_borrow_data()?;
    if buyer_token_data.len() < 165 {
        return Err(ProgramError::InvalidAccountData);
    }
    let buyer_mint = Pubkey::new_from_array(
        buyer_token_data[0..32].try_into()
            .map_err(|_| ProgramError::InvalidAccountData)?
    );

    // SECURITY: Validate buyer_token_account belongs to buyer
    // Owner is at offset 32-64 in SPL Token account
    let token_account_owner = Pubkey::new_from_array(
        buyer_token_data[32..64].try_into()
            .map_err(|_| ProgramError::InvalidAccountData)?
    );

    if token_account_owner != *buyer.key {
        msg!("Token account owner mismatch: expected {}, got {}", buyer.key, token_account_owner);
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // Validate mints match
    if vault_mint != buyer_mint {
        msg!("Token mint mismatch: vault={}, buyer={}", vault_mint, buyer_mint);
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // Release borrows before continuing
    drop(vault_data);
    drop(buyer_token_data);

    if chainlink_program.key != &CHAINLINK_PROGRAM_ID {
        return Err(OndrixError::InvalidPriceFeed.into());
    }

    if price_feed_account.key != &DEVNET_FEED && price_feed_account.key != &MAINNET_FEED {
        return Err(OndrixError::InvalidPriceFeed.into());
    }

    let round_data = chainlink::latest_round_data(
        chainlink_program.clone(),
        price_feed_account.clone(),
    )?;

    let clock = Clock::get()?;
    if clock.unix_timestamp - round_data.timestamp as i64 > MAX_PRICE_AGE_SECONDS {
        return Err(OndrixError::StalePriceFeed.into());
    }

    let price = round_data.answer;
    if price <= 0 {
        return Err(OndrixError::InvalidPriceFeed.into());
    }

    let tokens = calculate_tokens(price, sol_amount)?;
    if tokens == 0 {
        return Err(OndrixError::InvalidAmount.into());
    }

    invoke(
        &system_instruction::transfer(buyer.key, sol_vault.key, sol_amount),
        &[buyer.clone(), sol_vault.clone(), system_program.clone()],
    )?;

    let transfer_ix = spl_transfer(
        token_program.key,
        token_vault.key,
        buyer_token_account.key,
        token_vault_authority.key,
        &[],
        tokens,
    )?;

    invoke_signed(
        &transfer_ix,
        &[
            token_program.clone(),
            token_vault.clone(),
            buyer_token_account.clone(),
            token_vault_authority.clone(),
        ],
        &[&[b"token_vault", sale_account.key.as_ref(), &[sale_state.token_vault_bump]]],
    )?;

    sale_state.total_collected = sale_state
        .total_collected
        .checked_add(sol_amount)
        .ok_or(OndrixError::Overflow)?;
    sale_state.serialize(&mut &mut sale_account.data.borrow_mut()[..])?;

    Ok(())
}


fn withdraw(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let accounts_iter = &mut accounts.iter();
    let sale_account = next_account_info(accounts_iter)?;
    let treasury = next_account_info(accounts_iter)?; // Treasury signer
    let sol_vault = next_account_info(accounts_iter)?;
    let recipient = next_account_info(accounts_iter)?;
    let system_program = next_account_info(accounts_iter)?;

    if !treasury.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    // Validate sale_account is owned by this program
    if sale_account.owner != program_id {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    let mut sale_state = SaleState::deserialize(&mut &sale_account.data.borrow()[..])?;

    // Check if signer is treasury
    if sale_state.treasury != *treasury.key {
        return Err(OndrixError::Unauthorized.into());
    }

    // Validate sol_vault PDA
    let (expected_sol_vault, _) = Pubkey::find_program_address(&[b"sol_vault", sale_account.key.as_ref()], program_id);
    if sol_vault.key != &expected_sol_vault {
        return Err(OndrixError::Unauthorized.into());
    }

    // SECURITY: Validate sol_vault is owned by system program (not a token account or program)
    if sol_vault.owner != &system_program::id() {
        msg!("SOL vault has invalid owner: {}", sol_vault.owner);
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // SECURITY: Validate recipient is owned by system program (can't be a PDA without private key)
    // This prevents accidentally sending SOL to a PDA that nobody controls
    if recipient.owner != &system_program::id() {
        msg!("Recipient must be a system account, not owned by: {}", recipient.owner);
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // Validate system_program
    if system_program.key != &system_program::id() {
        return Err(OndrixError::InvalidProgramAccount.into());
    }

    // Get actual vault balance (more secure than trusting total_collected)
    let vault_lamports = sol_vault.lamports();

    // SECURITY: Use actual balance instead of total_collected
    // This prevents issues if total_collected is out of sync
    let amount = vault_lamports
        .checked_sub(solana_program::rent::Rent::default().minimum_balance(0))
        .ok_or(OndrixError::InvalidAmount)?;

    if amount == 0 {
        msg!("No SOL available to withdraw (balance: {})", vault_lamports);
        return Err(OndrixError::InvalidAmount.into());
    }


    invoke_signed(
        &system_instruction::transfer(sol_vault.key, recipient.key, amount),
        &[sol_vault.clone(), recipient.clone(), system_program.clone()],
        &[&[b"sol_vault", sale_account.key.as_ref(), &[sale_state.sol_vault_bump]]],
    )?;

    sale_state.total_collected = 0;
    sale_state.serialize(&mut &mut sale_account.data.borrow_mut()[..])?;

    Ok(())
}

fn withdraw_tokens(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    amount: u64,
) -> ProgramResult {
    let accounts_iter = &mut accounts.iter();
    let sale_account = next_account_info(accounts_iter)?;
    let treasury = next_account_info(accounts_iter)?; // Treasury signer
    let token_vault_authority = next_account_info(accounts_iter)?;
    let token_vault = next_account_info(accounts_iter)?;
    let recipient_token_account = next_account_info(accounts_iter)?;
    let token_program = next_account_info(accounts_iter)?;
    let token_mint = next_account_info(accounts_iter)?; // Add token_mint for validation

    if !treasury.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    // Validate sale_account is owned by this program
    if sale_account.owner != program_id {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    let sale_state = SaleState::deserialize(&mut &sale_account.data.borrow()[..])?;

    // Check if signer is treasury
    if sale_state.treasury != *treasury.key {
        return Err(OndrixError::Unauthorized.into());
    }

    // Validate token_vault_authority PDA
    let (expected_token_auth, _) = Pubkey::find_program_address(&[b"token_vault", sale_account.key.as_ref()], program_id);
    if token_vault_authority.key != &expected_token_auth {
        return Err(OndrixError::Unauthorized.into());
    }

    // Validate token_vault is owned by SPL Token program
    if token_vault.owner != &spl_token::id() {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // Validate recipient_token_account is owned by SPL Token program
    if recipient_token_account.owner != &spl_token::id() {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    // Validate token_program
    if token_program.key != &spl_token::id() {
        return Err(OndrixError::InvalidProgramAccount.into());
    }

    // SECURITY: Validate token_vault and recipient have the correct mint
    // Use a block to ensure borrows are dropped before CPI
    {
        // Parse token_vault account to verify mint
        let vault_data = token_vault.try_borrow_data()?;
        if vault_data.len() < 165 {
            return Err(ProgramError::InvalidAccountData);
        }
        // Mint is at offset 0-32 in SPL Token account
        let vault_mint = Pubkey::new_from_array(
            vault_data[0..32].try_into()
                .map_err(|_| ProgramError::InvalidAccountData)?
        );

        // Parse recipient_token_account to verify mint
        let recipient_data = recipient_token_account.try_borrow_data()?;
        if recipient_data.len() < 165 {
            return Err(ProgramError::InvalidAccountData);
        }
        let recipient_mint = Pubkey::new_from_array(
            recipient_data[0..32].try_into()
                .map_err(|_| ProgramError::InvalidAccountData)?
        );

        // Both must match the provided token_mint
        if vault_mint != *token_mint.key || recipient_mint != *token_mint.key {
            msg!("Token mint mismatch: vault={}, recipient={}, expected={}",
                 vault_mint, recipient_mint, token_mint.key);
            return Err(OndrixError::InvalidAccountOwner.into());
        }

        // SECURITY: Validate amount is not zero and not exceeding balance
        if amount == 0 {
            return Err(OndrixError::InvalidAmount.into());
        }

        // Check vault balance (amount is at offset 64-72 in SPL Token account)
        let vault_amount = u64::from_le_bytes(
            vault_data[64..72].try_into()
                .map_err(|_| ProgramError::InvalidAccountData)?
        );

        if amount > vault_amount {
            msg!("Insufficient token balance: requested={}, available={}", amount, vault_amount);
            return Err(OndrixError::InvalidAmount.into());
        }
        // vault_data and recipient_data are automatically dropped here
    }

    // Transfer tokens from vault to recipient
    let transfer_ix = spl_transfer(
        token_program.key,
        token_vault.key,
        recipient_token_account.key,
        token_vault_authority.key,
        &[],
        amount,
    )?;

    invoke_signed(
        &transfer_ix,
        &[
            token_program.clone(),
            token_vault.clone(),
            recipient_token_account.clone(),
            token_vault_authority.clone(),
        ],
        &[&[b"token_vault", sale_account.key.as_ref(), &[sale_state.token_vault_bump]]],
    )?;


    Ok(())
}

fn get_token_rate(accounts: &[AccountInfo]) -> ProgramResult {
    let accounts_iter = &mut accounts.iter();
    let chainlink_program = next_account_info(accounts_iter)?;
    let price_feed_account = next_account_info(accounts_iter)?;

    if chainlink_program.key != &CHAINLINK_PROGRAM_ID {
        msg!("Invalid Chainlink program: {}", chainlink_program.key);
        return Err(OndrixError::InvalidPriceFeed.into());
    }

    if price_feed_account.key != &DEVNET_FEED && price_feed_account.key != &MAINNET_FEED {
        msg!("Invalid price feed: {}", price_feed_account.key);
        return Err(OndrixError::InvalidPriceFeed.into());
    }

    let round_data = chainlink::latest_round_data(
        chainlink_program.clone(),
        price_feed_account.clone(),
    )?;

    let clock = Clock::get()?;
    if clock.unix_timestamp - round_data.timestamp as i64 > MAX_PRICE_AGE_SECONDS {
        msg!("Stale price feed: {} > {}", clock.unix_timestamp - round_data.timestamp as i64, MAX_PRICE_AGE_SECONDS);
        return Err(OndrixError::StalePriceFeed.into());
    }

    let price = round_data.answer;
    if price <= 0 {
        msg!("Invalid price: {}", price);
        return Err(OndrixError::InvalidPriceFeed.into());
    }

    let tokens_per_sol = calculate_tokens(price, LAMPORTS_PER_SOL)?;

    msg!("SOL/USD Price: {}", price);
    msg!("Tokens per 1 SOL: {}", tokens_per_sol);

    Ok(())
}

fn transfer_ownership(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
) -> ProgramResult {
    let accounts_iter = &mut accounts.iter();
    let sale_account = next_account_info(accounts_iter)?;
    let current_owner = next_account_info(accounts_iter)?;
    let new_owner = next_account_info(accounts_iter)?;

    if !current_owner.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    // Validate sale_account is owned by this program
    if sale_account.owner != program_id {
        return Err(OndrixError::InvalidAccountOwner.into());
    }

    let mut sale_state = SaleState::deserialize(&mut &sale_account.data.borrow()[..])?;

    if sale_state.owner != *current_owner.key {
        return Err(OndrixError::Unauthorized.into());
    }

    sale_state.owner = *new_owner.key;

    sale_state.serialize(&mut &mut sale_account.data.borrow_mut()[..])?;

    Ok(())
}
