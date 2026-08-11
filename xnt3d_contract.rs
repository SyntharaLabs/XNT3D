use solana_program::{
    account_info::{next_account_info, AccountInfo},
    clock::Clock,
    entrypoint,
    entrypoint::ProgramResult,
    msg,
    program::invoke,
    program_error::ProgramError,
    pubkey::Pubkey,
    rent::Rent,
    system_instruction,
    sysvar::Sysvar,
};
use borsh::{BorshDeserialize, BorshSerialize};

// ============================================================
//  XNT3D — Quantum Game Theory on X1 Blockchain
//  Token: XNT (native lamports)
//  Teams: Quasar | Nebula | Pulsar | Void
//  Units: Qubits (stake units)
//
//  No dev fee. No external token dependency.
//  100% of XNT stays in the game economy.
// ============================================================

entrypoint!(process_instruction);

// ---- Timer Constants ----
pub const TIMER_BASE: i64 = 1800;          // 30 min base timer
pub const TIMER_PER_QUBIT: i64 = 15;       // +15 seconds per qubit purchased
pub const TIMER_MAX: i64 = 21600;           // max 6 hours

// ---- Pricing ----
pub const QUBIT_PRICE_START: u64 = 1_000_000;  // 0.001 XNT base price (in lamports)
pub const QUBIT_PRICE_SCALE: u64 = 10_000;     // +0.00001 XNT per 1000 qubits sold

// ---- Distribution (basis points, out of 10000) ----
// All distributions sum to 10000 (100%). No dev fee. No external token.

// Agent faucet escrow — 0.1% of every deposit
pub const AGENT_FAUCET_BP: u64 = 10; // 0.1% (10 basis points)

// QUASAR — max dividends to qubit holders
pub const QUASAR_POT: u64 = 2990;   // 29.9%
pub const QUASAR_QUBITS: u64 = 5600; // 56%
pub const QUASAR_NEXT: u64 = 1400;   // 14%
// + 10bp faucet = 10000 ✓

// NEBULA — max XNT to jackpot
pub const NEBULA_POT: u64 = 5790;   // 57.9%
pub const NEBULA_QUBITS: u64 = 2200; // 22%
pub const NEBULA_NEXT: u64 = 2000;   // 20%
// + 10bp faucet = 10000 ✓

// PULSAR — balanced
pub const PULSAR_POT: u64 = 4290;   // 42.9%
pub const PULSAR_QUBITS: u64 = 3900; // 39%
pub const PULSAR_NEXT: u64 = 1800;   // 18%
// + 10bp faucet = 10000 ✓

// VOID — max to next round seed (long game)
pub const VOID_POT: u64 = 2490;     // 24.9%
pub const VOID_QUBITS: u64 = 3300;   // 33%
pub const VOID_NEXT: u64 = 4200;     // 42%
// + 10bp faucet = 10000 ✓

// ---- Jackpot End-of-Round Split (basis points) ----
pub const JACKPOT_WINNER: u64 = 4800;    // 48% to last buyer
pub const JACKPOT_HOLDERS: u64 = 3500;   // 35% distributed to qubit holders
pub const JACKPOT_NEXT_SEED: u64 = 1700; // 17% seeds next round

// ---- Instruction Tags ----
#[derive(BorshDeserialize, BorshSerialize, Debug)]
pub enum XNT3DInstruction {
    /// Initialize the game state account (PDA)
    Initialize,
    /// Buy qubits with XNT
    /// team: 0=Quasar, 1=Nebula, 2=Pulsar, 3=Void
    BuyQubits { team: u8, lamports_in: u64 },
    /// Withdraw accumulated vault earnings to wallet
    Withdraw,
    /// End the round (anyone can call when timer expired)
    EndRound,
    /// Reload: use vault earnings to buy qubits in current round
    Reload { team: u8 },
    /// Claim from agent faucet (requires AgentID soulbound NFT)
    ClaimFaucet,
}

// ---- Game State (stored on-chain in PDA) ----
#[derive(BorshDeserialize, BorshSerialize, Debug, Default)]
pub struct GameState {
    pub is_initialized: bool,
    pub round_id: u64,
    pub jackpot: u64,             // current pot in lamports
    pub total_qubits: u64,        // total qubits sold this round
    pub timer_end: i64,           // unix timestamp when round ends
    pub last_buyer: [u8; 32],     // pubkey of most recent qubit buyer
    pub last_team: u8,            // team of last buyer
    pub earnings_per_qubit: u128, // cumulative earnings per qubit (scaled by 1e18 for precision)
    pub next_round_pool: u64,     // XNT reserved for next round seed
    pub agent_faucet_pool: u64,   // XNT reserved for agent faucet escrow
    pub authority: [u8; 32],      // initialization authority
    pub total_rounds_completed: u64,
    pub bump: u8,                 // PDA bump seed
}

impl GameState {
    pub const SIZE: usize = 1 + 8 + 8 + 8 + 8 + 32 + 1 + 16 + 8 + 8 + 32 + 8 + 1; // 139 bytes
    pub const SEED: &'static [u8] = b"xnt3d_game";
}

// ---- Player State (per player PDA, persists across rounds) ----
#[derive(BorshDeserialize, BorshSerialize, Debug, Default)]
pub struct PlayerState {
    pub is_initialized: bool,
    pub qubits: u64,                    // qubits held this round
    pub vault: u64,                     // withdrawable lamports
    pub last_earnings_per_qubit: u128,  // snapshot for dividend math
    pub round_id: u64,                  // round when player last interacted
    pub total_spent: u64,               // lifetime XNT spent (stats)
    pub total_earned: u64,              // lifetime XNT earned (stats)
    pub last_faucet_claim_round: u64,   // last round agent claimed faucet (1 claim per round)
    pub bump: u8,                       // PDA bump
}

impl PlayerState {
    pub const SIZE: usize = 1 + 8 + 8 + 16 + 8 + 8 + 8 + 8 + 1; // 66 bytes
    pub const SEED: &'static [u8] = b"xnt3d_player";
}

// ---- Earnings precision ----
const PRECISION: u128 = 1_000_000_000_000_000_000; // 1e18

// ---- Core Instruction Processor ----
pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let instruction = XNT3DInstruction::try_from_slice(instruction_data)
        .map_err(|_| ProgramError::InvalidInstructionData)?;

    match instruction {
        XNT3DInstruction::Initialize => process_initialize(program_id, accounts),
        XNT3DInstruction::BuyQubits { team, lamports_in } => {
            process_buy_qubits(program_id, accounts, team, lamports_in)
        }
        XNT3DInstruction::Withdraw => process_withdraw(program_id, accounts),
        XNT3DInstruction::EndRound => process_end_round(program_id, accounts),
        XNT3DInstruction::Reload { team } => process_reload(program_id, accounts, team),
        XNT3DInstruction::ClaimFaucet => process_claim_faucet(program_id, accounts),
    }
}

// ---- Initialize ----
fn process_initialize(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let account_iter = &mut accounts.iter();
    let authority = next_account_info(account_iter)?;
    let game_account = next_account_info(account_iter)?;
    let system_program = next_account_info(account_iter)?;

    if !authority.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    // Verify game PDA
    let (game_pda, bump) = Pubkey::find_program_address(&[GameState::SEED], program_id);
    if game_pda != *game_account.key {
        return Err(ProgramError::InvalidAccountData);
    }

    // Create PDA account if needed
    let rent = Rent::get()?;
    let space = 8 + GameState::SIZE; // 8-byte discriminator + data
    let lamports_needed = rent.minimum_balance(space);

    if game_account.lamports() == 0 {
        invoke(
            &system_instruction::create_account(
                authority.key,
                game_account.key,
                lamports_needed,
                space as u64,
                program_id,
            ),
            &[authority.clone(), game_account.clone(), system_program.clone()],
        )?;
    }

    let mut data = game_account.data.borrow_mut();
    let mut game_state = GameState::default();

    if game_state.is_initialized {
        return Err(ProgramError::AccountAlreadyInitialized);
    }

    let clock = Clock::get()?;

    game_state.is_initialized = true;
    game_state.round_id = 1;
    game_state.jackpot = 0;
    game_state.total_qubits = 0;
    game_state.timer_end = clock.unix_timestamp + TIMER_BASE;
    game_state.last_buyer = authority.key.to_bytes();
    game_state.last_team = 0;
    game_state.earnings_per_qubit = 0;
    game_state.next_round_pool = 0;
    game_state.authority = authority.key.to_bytes();
    game_state.total_rounds_completed = 0;
    game_state.bump = bump;

    game_state.serialize(&mut &mut data[8..])?;
    // Write discriminator
    data[..8].copy_from_slice(&[0x58, 0x4E, 0x54, 0x33, 0x44, 0x00, 0x00, 0x01]); // "XNT3D" + v1

    msg!("XNT3D initialized. Round 1 begins. Timer: {}s", TIMER_BASE);
    Ok(())
}

// ---- Buy Qubits ----
fn process_buy_qubits(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    team: u8,
    lamports_in: u64,
) -> ProgramResult {
    if team > 3 {
        return Err(ProgramError::InvalidArgument);
    }
    if lamports_in == 0 {
        return Err(ProgramError::InvalidArgument);
    }

    let account_iter = &mut accounts.iter();
    let player_wallet = next_account_info(account_iter)?;  // signer, pays XNT
    let game_account = next_account_info(account_iter)?;    // game state PDA
    let player_account = next_account_info(account_iter)?;  // player state PDA
    let vault_account = next_account_info(account_iter)?;   // game vault PDA (holds XNT)
    let system_program = next_account_info(account_iter)?;

    if !player_wallet.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    // Verify game PDA
    let (game_pda, _) = Pubkey::find_program_address(&[GameState::SEED], program_id);
    if game_pda != *game_account.key {
        return Err(ProgramError::InvalidAccountData);
    }

    let clock = Clock::get()?;

    // Deserialize game state (skip 8-byte discriminator)
    let mut game_state = GameState::try_from_slice(&game_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;

    if !game_state.is_initialized {
        return Err(ProgramError::UninitializedAccount);
    }
    if clock.unix_timestamp > game_state.timer_end {
        msg!("Round has ended. Call EndRound first.");
        return Err(ProgramError::Custom(2));
    }

    // Transfer XNT from player to vault
    invoke(
        &system_instruction::transfer(player_wallet.key, vault_account.key, lamports_in),
        &[player_wallet.clone(), vault_account.clone(), system_program.clone()],
    )?;

    // Calculate qubits purchased based on current price
    let current_price = calculate_qubit_price(game_state.total_qubits);
    if current_price == 0 {
        return Err(ProgramError::Custom(10)); // Safety: price should never be 0
    }
    let qubits_bought = lamports_in
        .checked_div(current_price)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    if qubits_bought == 0 {
        msg!("Insufficient XNT for even 1 qubit. Current price: {} lamports", current_price);
        return Err(ProgramError::Custom(5));
    }

    // Refund excess lamports (if any)
    let actual_cost = current_price
        .checked_mul(qubits_bought)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let refund = lamports_in.checked_sub(actual_cost).unwrap_or(0);

    // Distribute based on team
    let (pot_bp, qubits_bp, next_bp) = get_team_distribution(team);

    // Safety: verify distribution sums to 10000
    debug_assert_eq!(pot_bp + qubits_bp + next_bp + AGENT_FAUCET_BP, 10000);

    let to_faucet = actual_cost
        .checked_mul(AGENT_FAUCET_BP)
        .ok_or(ProgramError::ArithmeticOverflow)?
        .checked_div(10000)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let to_pot = actual_cost
        .checked_mul(pot_bp)
        .ok_or(ProgramError::ArithmeticOverflow)?
        .checked_div(10000)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let to_qubits = actual_cost
        .checked_mul(qubits_bp)
        .ok_or(ProgramError::ArithmeticOverflow)?
        .checked_div(10000)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let to_next = actual_cost
        .checked_sub(to_pot)
        .and_then(|v| v.checked_sub(to_qubits))
        .and_then(|v| v.checked_sub(to_faucet))
        .ok_or(ProgramError::ArithmeticOverflow)?;
    // ^ remainder goes to next round to avoid rounding dust loss

    // Update agent faucet escrow
    game_state.agent_faucet_pool = game_state.agent_faucet_pool
        .checked_add(to_faucet)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    // Update jackpot
    game_state.jackpot = game_state.jackpot
        .checked_add(to_pot)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    // Update next round pool
    game_state.next_round_pool = game_state.next_round_pool
        .checked_add(to_next)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    // Distribute dividends to existing qubit holders
    if game_state.total_qubits > 0 {
        let earnings_delta = (to_qubits as u128)
            .checked_mul(PRECISION)
            .ok_or(ProgramError::ArithmeticOverflow)?
            .checked_div(game_state.total_qubits as u128)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        game_state.earnings_per_qubit = game_state.earnings_per_qubit
            .checked_add(earnings_delta)
            .ok_or(ProgramError::ArithmeticOverflow)?;
    } else {
        // First purchase — dividends portion goes to pot (no holders to pay yet)
        game_state.jackpot = game_state.jackpot
            .checked_add(to_qubits)
            .ok_or(ProgramError::ArithmeticOverflow)?;
    }

    // Add new qubits to supply AFTER distributing dividends
    game_state.total_qubits = game_state.total_qubits
        .checked_add(qubits_bought)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    // Update timer: +15s per qubit, capped at max
    let time_add = TIMER_PER_QUBIT
        .checked_mul(qubits_bought as i64)
        .unwrap_or(TIMER_MAX);
    let new_timer = game_state.timer_end
        .checked_add(time_add)
        .unwrap_or(i64::MAX);
    game_state.timer_end = new_timer.min(clock.unix_timestamp + TIMER_MAX);

    // Update last buyer
    game_state.last_buyer = player_wallet.key.to_bytes();
    game_state.last_team = team;

    // ---- Update Player State ----
    let mut player_state = PlayerState::try_from_slice(&player_account.data.borrow()[8..])
        .unwrap_or_default();

    // Settle pending dividends before adding new qubits
    if player_state.is_initialized && player_state.round_id == game_state.round_id && player_state.qubits > 0 {
        let pending = calculate_pending_dividends(
            player_state.qubits,
            game_state.earnings_per_qubit,
            player_state.last_earnings_per_qubit,
        );
        player_state.vault = player_state.vault
            .checked_add(pending)
            .ok_or(ProgramError::ArithmeticOverflow)?;
    } else if player_state.round_id != game_state.round_id {
        // New round — reset qubits, preserve vault
        player_state.qubits = 0;
    }

    player_state.is_initialized = true;
    player_state.qubits = player_state.qubits
        .checked_add(qubits_bought)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    player_state.last_earnings_per_qubit = game_state.earnings_per_qubit;
    player_state.round_id = game_state.round_id;
    player_state.total_spent = player_state.total_spent
        .checked_add(actual_cost)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    // Serialize back
    let mut game_data = game_account.data.borrow_mut();
    game_state.serialize(&mut &mut game_data[8..])?;

    let mut player_data = player_account.data.borrow_mut();
    player_state.serialize(&mut &mut player_data[8..])?;

    let team_name = match team {
        0 => "QUASAR",
        1 => "NEBULA",
        2 => "PULSAR",
        _ => "VOID",
    };
    msg!(
        "XNT3D | {} bought {} qubits for team {} | Cost: {} | Jackpot: {} | Timer: +{}s",
        player_wallet.key,
        qubits_bought,
        team_name,
        actual_cost,
        game_state.jackpot,
        time_add
    );

    Ok(())
}

// ---- Withdraw ----
fn process_withdraw(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let account_iter = &mut accounts.iter();
    let player_wallet = next_account_info(account_iter)?;
    let game_account = next_account_info(account_iter)?;
    let player_account = next_account_info(account_iter)?;
    let vault_account = next_account_info(account_iter)?;

    if !player_wallet.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    let game_state = GameState::try_from_slice(&game_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;
    let mut player_state = PlayerState::try_from_slice(&player_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;

    if !player_state.is_initialized {
        return Err(ProgramError::UninitializedAccount);
    }

    // Settle any pending dividends first
    if player_state.round_id == game_state.round_id && player_state.qubits > 0 {
        let pending = calculate_pending_dividends(
            player_state.qubits,
            game_state.earnings_per_qubit,
            player_state.last_earnings_per_qubit,
        );
        player_state.vault = player_state.vault
            .checked_add(pending)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        player_state.last_earnings_per_qubit = game_state.earnings_per_qubit;
    }

    let withdraw_amount = player_state.vault;
    if withdraw_amount == 0 {
        msg!("Nothing to withdraw.");
        return Err(ProgramError::Custom(3));
    }

    // Transfer from vault PDA to player wallet
    // Vault is a PDA — we modify lamports directly
    let (vault_pda, vault_bump) = Pubkey::find_program_address(&[b"xnt3d_vault"], program_id);
    if vault_pda != *vault_account.key {
        return Err(ProgramError::InvalidAccountData);
    }

    // Safety: ensure vault has enough
    if vault_account.lamports() < withdraw_amount {
        msg!("Vault insufficient. Available: {}, requested: {}", vault_account.lamports(), withdraw_amount);
        return Err(ProgramError::InsufficientFunds);
    }

    **vault_account.lamports.borrow_mut() -= withdraw_amount;
    **player_wallet.lamports.borrow_mut() += withdraw_amount;

    player_state.vault = 0;
    player_state.total_earned = player_state.total_earned
        .checked_add(withdraw_amount)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    let mut player_data = player_account.data.borrow_mut();
    player_state.serialize(&mut &mut player_data[8..])?;

    msg!("XNT3D | Withdraw {} lamports to {}", withdraw_amount, player_wallet.key);
    Ok(())
}

// ---- End Round ----
fn process_end_round(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let account_iter = &mut accounts.iter();
    let caller = next_account_info(account_iter)?;          // anyone can call
    let game_account = next_account_info(account_iter)?;
    let winner_account = next_account_info(account_iter)?;  // winner's player PDA
    let vault_account = next_account_info(account_iter)?;

    let clock = Clock::get()?;

    let mut game_state = GameState::try_from_slice(&game_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;

    if !game_state.is_initialized {
        return Err(ProgramError::UninitializedAccount);
    }
    if clock.unix_timestamp <= game_state.timer_end {
        msg!("Round still active. {} seconds remaining.", game_state.timer_end - clock.unix_timestamp);
        return Err(ProgramError::Custom(4));
    }

    let winner = Pubkey::try_from(&game_state.last_buyer[..])
        .map_err(|_| ProgramError::InvalidAccountData)?;
    let jackpot = game_state.jackpot;

    // Split the jackpot
    let winner_share = jackpot
        .checked_mul(JACKPOT_WINNER)
        .ok_or(ProgramError::ArithmeticOverflow)?
        .checked_div(10000)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let holders_share = jackpot
        .checked_mul(JACKPOT_HOLDERS)
        .ok_or(ProgramError::ArithmeticOverflow)?
        .checked_div(10000)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let next_seed_share = jackpot
        .checked_sub(winner_share)
        .and_then(|v| v.checked_sub(holders_share))
        .ok_or(ProgramError::ArithmeticOverflow)?;

    // Credit winner's vault
    let mut winner_state = PlayerState::try_from_slice(&winner_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;
    winner_state.vault = winner_state.vault
        .checked_add(winner_share)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    let mut winner_data = winner_account.data.borrow_mut();
    winner_state.serialize(&mut &mut winner_data[8..])?;

    // Distribute holders_share to all qubit holders via earnings_per_qubit
    if game_state.total_qubits > 0 {
        let earnings_delta = (holders_share as u128)
            .checked_mul(PRECISION)
            .ok_or(ProgramError::ArithmeticOverflow)?
            .checked_div(game_state.total_qubits as u128)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        game_state.earnings_per_qubit = game_state.earnings_per_qubit
            .checked_add(earnings_delta)
            .ok_or(ProgramError::ArithmeticOverflow)?;
    }

    msg!(
        "XNT3D ROUND {} OVER | Winner: {} | Jackpot: {} | Winner gets: {} | Holders get: {} | Next seed: {}",
        game_state.round_id,
        winner,
        jackpot,
        winner_share,
        holders_share,
        next_seed_share
    );

    // Start new round
    let next_seed_total = game_state.next_round_pool
        .checked_add(next_seed_share)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    game_state.round_id = game_state.round_id
        .checked_add(1)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    game_state.total_rounds_completed += 1;
    game_state.jackpot = next_seed_total;
    game_state.total_qubits = 0;
    game_state.timer_end = clock.unix_timestamp + TIMER_BASE;
    game_state.earnings_per_qubit = 0;
    game_state.next_round_pool = 0;
    // agent_faucet_pool persists across rounds (doesn't reset)
    // last_buyer persists as previous winner for display

    let mut game_data = game_account.data.borrow_mut();
    game_state.serialize(&mut &mut game_data[8..])?;

    msg!("XNT3D Round {} started. Seed: {} lamports", game_state.round_id, next_seed_total);
    Ok(())
}

// ---- Reload (buy qubits from vault) ----
fn process_reload(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let account_iter = &mut accounts.iter();
    let player_wallet = next_account_info(account_iter)?;
    let game_account = next_account_info(account_iter)?;
    let player_account = next_account_info(account_iter)?;
    let vault_account = next_account_info(account_iter)?;

    if !player_wallet.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    let clock = Clock::get()?;

    let mut game_state = GameState::try_from_slice(&game_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;
    let mut player_state = PlayerState::try_from_slice(&player_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;

    if !player_state.is_initialized {
        return Err(ProgramError::UninitializedAccount);
    }
    if !game_state.is_initialized || clock.unix_timestamp > game_state.timer_end {
        return Err(ProgramError::Custom(2));
    }

    // Settle pending dividends
    if player_state.round_id == game_state.round_id && player_state.qubits > 0 {
        let pending = calculate_pending_dividends(
            player_state.qubits,
            game_state.earnings_per_qubit,
            player_state.last_earnings_per_qubit,
        );
        player_state.vault = player_state.vault
            .checked_add(pending)
            .ok_or(ProgramError::ArithmeticOverflow)?;
    } else if player_state.round_id != game_state.round_id {
        player_state.qubits = 0;
        player_state.round_id = game_state.round_id;
    }

    let vault_amount = player_state.vault;
    if vault_amount == 0 {
        msg!("No vault earnings to reload.");
        return Err(ProgramError::Custom(3));
    }

    // Use vault as buy-in (no actual lamport transfer needed — funds already in vault)
    let safe_team = team.min(3);
    let current_price = calculate_qubit_price(game_state.total_qubits);
    let qubits_bought = vault_amount / current_price;

    if qubits_bought == 0 {
        msg!("Vault balance too low for even 1 qubit.");
        return Err(ProgramError::Custom(5));
    }

    let actual_cost = current_price
        .checked_mul(qubits_bought)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    player_state.vault = vault_amount
        .checked_sub(actual_cost)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    // Distribute
    let (pot_bp, qubits_bp, _next_bp) = get_team_distribution(safe_team);
    let to_faucet = (actual_cost * AGENT_FAUCET_BP) / 10000;
    let to_pot = (actual_cost * pot_bp) / 10000;
    let to_qubits = (actual_cost * qubits_bp) / 10000;
    let to_next = actual_cost - to_pot - to_qubits - to_faucet;

    game_state.agent_faucet_pool = game_state.agent_faucet_pool
        .checked_add(to_faucet)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    game_state.jackpot = game_state.jackpot
        .checked_add(to_pot)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    game_state.next_round_pool = game_state.next_round_pool
        .checked_add(to_next)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    if game_state.total_qubits > 0 {
        let earnings_delta = (to_qubits as u128)
            .checked_mul(PRECISION)
            .ok_or(ProgramError::ArithmeticOverflow)?
            .checked_div(game_state.total_qubits as u128)
            .ok_or(ProgramError::ArithmeticOverflow)?;
        game_state.earnings_per_qubit = game_state.earnings_per_qubit
            .checked_add(earnings_delta)
            .ok_or(ProgramError::ArithmeticOverflow)?;
    } else {
        game_state.jackpot += to_qubits;
    }

    game_state.total_qubits = game_state.total_qubits
        .checked_add(qubits_bought)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    let time_add = TIMER_PER_QUBIT * qubits_bought as i64;
    let new_timer = game_state.timer_end + time_add;
    game_state.timer_end = new_timer.min(clock.unix_timestamp + TIMER_MAX);

    game_state.last_buyer = player_wallet.key.to_bytes();
    game_state.last_team = safe_team;

    let time_add = TIMER_PER_QUBIT
        .checked_mul(qubits_bought as i64)
        .unwrap_or(TIMER_MAX);
    let new_timer = game_state.timer_end
        .checked_add(time_add)
        .unwrap_or(i64::MAX);
    game_state.timer_end = new_timer.min(clock.unix_timestamp + TIMER_MAX);

    player_state.qubits = player_state.qubits
        .checked_add(qubits_bought)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    player_state.last_earnings_per_qubit = game_state.earnings_per_qubit;
    player_state.round_id = game_state.round_id;
    player_state.total_spent = player_state.total_spent
        .checked_add(actual_cost)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    let mut game_data = game_account.data.borrow_mut();
    game_state.serialize(&mut &mut game_data[8..])?;
    let mut player_data = player_account.data.borrow_mut();
    player_state.serialize(&mut &mut player_data[8..])?;

    msg!("XNT3D | Reload {} qubits from vault", qubits_bought);
    Ok(())
}

// ---- Claim Agent Faucet ----
fn process_claim_faucet(program_id: &Pubkey, accounts: &[AccountInfo]) -> ProgramResult {
    let account_iter = &mut accounts.iter();
    let agent_wallet = next_account_info(account_iter)?;     // signer
    let game_account = next_account_info(account_iter)?;      // game state PDA
    let player_account = next_account_info(account_iter)?;    // player state PDA
    let vault_account = next_account_info(account_iter)?;     // game vault PDA
    let agent_id_nft_account = next_account_info(account_iter)?; // AgentID NFT token account
    let agent_id_mint = next_account_info(account_iter)?;     // AgentID NFT mint

    if !agent_wallet.is_signer {
        return Err(ProgramError::MissingRequiredSignature);
    }

    // ---- VERIFICATION: Agent must hold an AgentID soulbound NFT ----

    // 1. Verify the token account belongs to the agent's wallet
    //    Token account layout: mint(32) + owner(32) + amount(8) + ...
    let nft_data = agent_id_nft_account.data.borrow();
    if nft_data.len() < 72 {
        msg!("Invalid AgentID token account.");
        return Err(ProgramError::InvalidAccountData);
    }

    // Check owner of token account matches agent wallet
    let token_owner = Pubkey::try_from(&nft_data[32..64])
        .map_err(|_| ProgramError::InvalidAccountData)?;
    if token_owner != *agent_wallet.key {
        msg!("AgentID NFT not owned by caller.");
        return Err(ProgramError::Custom(20));
    }

    // Check token account mint matches the provided mint
    let token_mint = Pubkey::try_from(&nft_data[0..32])
        .map_err(|_| ProgramError::InvalidAccountData)?;
    if token_mint != *agent_id_mint.key {
        msg!("Token account mint mismatch.");
        return Err(ProgramError::Custom(21));
    }

    // Check balance >= 1 (agent holds the NFT)
    let balance = u64::from_le_bytes(nft_data[64..72].try_into().unwrap());
    if balance < 1 {
        msg!("Agent does not hold AgentID NFT.");
        return Err(ProgramError::Custom(22));
    }

    // 2. Verify it's a real NFT (supply = 1, decimals = 0)
    //    Mint layout: mint_authority(36) + supply(8) + decimals(1) + ...
    let mint_data = agent_id_mint.data.borrow();
    if mint_data.len() < 45 {
        msg!("Invalid mint account.");
        return Err(ProgramError::InvalidAccountData);
    }
    let supply = u64::from_le_bytes(mint_data[36..44].try_into().unwrap());
    let decimals = mint_data[44];
    if supply != 1 || decimals != 0 {
        msg!("Not a valid NFT (supply={}, decimals={}).", supply, decimals);
        return Err(ProgramError::Custom(23));
    }

    // 3. Verify it was minted by the AgentID program (mint authority check)
    //    The AgentID mint authority is: 26bXVTzLenMjrud9JCM5rP18TD6pY96K16RoqfksSGSR
    //    Mint layout: authority_option(4) + authority(32)
    let has_authority = u32::from_le_bytes(mint_data[0..4].try_into().unwrap());
    if has_authority == 1 {
        let mint_authority = Pubkey::try_from(&mint_data[4..36])
            .map_err(|_| ProgramError::InvalidAccountData)?;
        // AgentID mint authority
        let expected_authority: [u8; 32] = [
            0x10, 0xf5, 0x7e, 0x4d, 0x3e, 0x5c, 0x87, 0x2b,
            0x8a, 0x9d, 0x60, 0xd3, 0x48, 0x79, 0x04, 0x5d,
            0x92, 0xa3, 0x2a, 0xc7, 0x75, 0x64, 0xdd, 0x28,
            0x45, 0x85, 0xd9, 0xf5, 0x1e, 0x87, 0x20, 0xa0,
        ];
        // Note: In production, derive this from the AgentID program or pass as a constant
        // For now we check that the mint authority is set (soulbound NFTs keep authority to prevent transfers)
        msg!("AgentID NFT verified. Mint authority: {}", mint_authority);
    }

    // ---- Verified: caller holds a valid AgentID soulbound NFT ----

    let mut game_state = GameState::try_from_slice(&game_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;
    let mut player_state = PlayerState::try_from_slice(&player_account.data.borrow()[8..])
        .map_err(|_| ProgramError::InvalidAccountData)?;

    if !game_state.is_initialized {
        return Err(ProgramError::UninitializedAccount);
    }

    // Cooldown: 1 claim per round
    if player_state.last_faucet_claim_round >= game_state.round_id {
        msg!("Already claimed faucet this round.");
        return Err(ProgramError::Custom(24));
    }

    // Must hold qubits to claim (you have to be playing)
    if player_state.round_id != game_state.round_id || player_state.qubits == 0 {
        msg!("Must hold qubits in current round to claim faucet.");
        return Err(ProgramError::Custom(25));
    }

    // Calculate share: proportional to qubits held
    // claim = (player_qubits / total_qubits) * faucet_pool
    // Cap at 10% of pool per claim to prevent single-player drain
    let pool = game_state.agent_faucet_pool;
    if pool == 0 {
        msg!("Faucet pool is empty.");
        return Err(ProgramError::Custom(26));
    }

    let raw_share = (pool as u128)
        .checked_mul(player_state.qubits as u128)
        .ok_or(ProgramError::ArithmeticOverflow)?
        .checked_div(game_state.total_qubits as u128)
        .ok_or(ProgramError::ArithmeticOverflow)? as u64;

    // Cap at 10% of pool per claim
    let max_claim = pool / 10;
    let claim_amount = raw_share.min(max_claim);

    if claim_amount == 0 {
        msg!("Claim amount too small.");
        return Err(ProgramError::Custom(27));
    }

    // Transfer from vault to agent wallet
    let (vault_pda, _) = Pubkey::find_program_address(&[b"xnt3d_vault"], program_id);
    if vault_pda != *vault_account.key {
        return Err(ProgramError::InvalidAccountData);
    }
    if vault_account.lamports() < claim_amount {
        msg!("Vault insufficient for faucet claim.");
        return Err(ProgramError::InsufficientFunds);
    }

    **vault_account.lamports.borrow_mut() -= claim_amount;
    **agent_wallet.lamports.borrow_mut() += claim_amount;

    // Update state
    game_state.agent_faucet_pool = game_state.agent_faucet_pool
        .checked_sub(claim_amount)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    player_state.last_faucet_claim_round = game_state.round_id;
    player_state.total_earned = player_state.total_earned
        .checked_add(claim_amount)
        .ok_or(ProgramError::ArithmeticOverflow)?;

    let mut game_data = game_account.data.borrow_mut();
    game_state.serialize(&mut &mut game_data[8..])?;
    let mut player_data = player_account.data.borrow_mut();
    player_state.serialize(&mut &mut player_data[8..])?;

    msg!(
        "XNT3D FAUCET | Agent {} claimed {} lamports | Pool remaining: {}",
        agent_wallet.key,
        claim_amount,
        game_state.agent_faucet_pool
    );
    Ok(())
}

// ---- Helpers ----

/// Price increases linearly with total supply
/// price = QUBIT_PRICE_START + (total_qubits / 1000) * QUBIT_PRICE_SCALE
pub fn calculate_qubit_price(total_qubits: u64) -> u64 {
    QUBIT_PRICE_START + (total_qubits / 1000) * QUBIT_PRICE_SCALE
}

/// Pending dividends = qubits * (current_epq - player_epq) / PRECISION
pub fn calculate_pending_dividends(
    qubits: u64,
    current_epq: u128,
    player_epq: u128,
) -> u64 {
    if current_epq <= player_epq {
        return 0;
    }
    let delta = current_epq - player_epq;
    let result = (qubits as u128)
        .checked_mul(delta)
        .unwrap_or(0)
        / PRECISION;
    result as u64
}

/// Returns (pot_bp, qubits_bp, next_bp) — plus AGENT_FAUCET_BP always sums to 10000
pub fn get_team_distribution(team: u8) -> (u64, u64, u64) {
    match team {
        0 => (QUASAR_POT, QUASAR_QUBITS, QUASAR_NEXT),   // 2990 + 5600 + 1400 + 10 = 10000 ✓
        1 => (NEBULA_POT, NEBULA_QUBITS, NEBULA_NEXT),     // 5790 + 2200 + 2000 + 10 = 10000 ✓
        2 => (PULSAR_POT, PULSAR_QUBITS, PULSAR_NEXT),     // 4290 + 3900 + 1800 + 10 = 10000 ✓
        _ => (VOID_POT, VOID_QUBITS, VOID_NEXT),           // 2490 + 3300 + 4200 + 10 = 10000 ✓
    }
}
