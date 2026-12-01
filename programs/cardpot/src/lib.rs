//! noyou (program `cardpot`): a pot-based, fully on-chain color-matching card game (official
//! UNO-style rules, minus the "call UNO" rule) for 2-4 players.
//!
//! * Every player pays the room's stake into the room account (the pot).
//! * Stakes are refundable only while the room is still filling up.
//! * The first player to empty their hand wins; the house takes `rake_bps`
//!   and the winner receives the rest.
//! * Hands are hidden using committed seed trees + MagicBlock VRF (see `cards.rs`).

use anchor_lang::prelude::*;
use solana_sha256_hasher::hashv;
use anchor_lang::system_program::{self, Transfer};
use ephemeral_rollups_sdk::anchor::vrf;
use ephemeral_rollups_sdk::vrf::{
    compat::Instruction as VrfInstruction,
    consts::{program_identity_pubkey, scoped_vrf_identity_const},
    instructions::{create_request_randomness_ix_const, RequestRandomnessParams},
    types::SerializableAccountMeta,
};

pub mod cards;
pub mod errors;
pub mod state;

use cards::*;
use errors::CardpotError;
use state::*;

declare_id!("DZSjtU92XuiUXeufVVYmzExPC1JZSaPLVrsYDC7MUUxH");

/// This program's identity PDA, which signs randomness requests.
pub const PROGRAM_IDENTITY: Pubkey = program_identity_pubkey(&crate::ID);

/// The VRF program's identity PDA scoped to this program. Only the VRF program
/// can sign as it, so its signature proves a callback is a genuine fulfillment.
/// Computed at compile time: the SDK's `#[vrf_callback]` macro derives it at
/// runtime, which costs ~700k compute units per callback.
pub const VRF_IDENTITY: Pubkey = Pubkey::new_from_array(scoped_vrf_identity_const(&crate::ID).0);

pub const CONFIG_SEED: &[u8] = b"config";
pub const ROOM_SEED: &[u8] = b"room";

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct ConfigArgs {
    pub treasury: Pubkey,
    pub oracle_queue: Pubkey,
    pub rake_bps: u16,
    pub min_stake: u64,
    pub turn_timeout_secs: i64,
    pub join_timeout_secs: i64,
    pub vrf_retry_secs: i64,
    pub vrf_abort_secs: i64,
    pub paused: bool,
}

impl ConfigArgs {
    fn apply(&self, c: &mut Config) -> Result<()> {
        require!(self.rake_bps <= MAX_RAKE_BPS, CardpotError::RakeTooHigh);
        require!(
            self.turn_timeout_secs > 0
                && self.join_timeout_secs > 0
                && self.vrf_retry_secs > 0
                && self.vrf_abort_secs > self.vrf_retry_secs,
            CardpotError::InvalidTimeouts
        );
        c.treasury = self.treasury;
        c.oracle_queue = self.oracle_queue;
        c.rake_bps = self.rake_bps;
        c.min_stake = self.min_stake;
        c.turn_timeout_secs = self.turn_timeout_secs;
        c.join_timeout_secs = self.join_timeout_secs;
        c.vrf_retry_secs = self.vrf_retry_secs;
        c.vrf_abort_secs = self.vrf_abort_secs;
        c.paused = self.paused;
        Ok(())
    }
}

#[program]
pub mod cardpot {
    use super::*;

    // ------------------------------------------------------------------ admin

    /// One-time setup. Only the program's upgrade authority can call it.
    pub fn init_config(ctx: Context<InitConfig>, args: ConfigArgs) -> Result<()> {
        let c = &mut ctx.accounts.config;
        c.admin = ctx.accounts.admin.key();
        c.bump = ctx.bumps.config;
        args.apply(c)
    }

    /// Changes affect only rooms created afterwards (rooms snapshot settings).
    pub fn update_config(ctx: Context<UpdateConfig>, args: ConfigArgs, new_admin: Option<Pubkey>) -> Result<()> {
        let c = &mut ctx.accounts.config;
        args.apply(c)?;
        if let Some(a) = new_admin {
            c.admin = a;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ lobby

    /// Creates a room and deposits the creator's stake.
    /// `allowlist` empty = public; otherwise only listed wallets (incl. creator) may join.
    /// `session` = optional session key (Pubkey::default() for none).
    pub fn create_room(
        ctx: Context<CreateRoom>,
        room_id: u64,
        stake: u64,
        max_players: u8,
        allowlist: Vec<Pubkey>,
        seed_root: [u8; 32],
        session: Pubkey,
    ) -> Result<()> {
        let cfg = &ctx.accounts.config;
        let creator = ctx.accounts.creator.key();
        require!(!cfg.paused, CardpotError::Paused);
        require!(stake >= cfg.min_stake && stake > 0, CardpotError::StakeTooLow);
        require!(
            (MIN_PLAYERS..=MAX_PLAYERS as u8).contains(&max_players),
            CardpotError::InvalidPlayerCount
        );
        require!(
            allowlist.len() <= max_players as usize && (allowlist.is_empty() || allowlist.contains(&creator)),
            CardpotError::InvalidAllowlist
        );
        require!(session != creator, CardpotError::WrongAccount);

        deposit(&ctx.accounts.system_program, &ctx.accounts.creator, ctx.accounts.room.to_account_info(), stake)?;

        let now = Clock::get()?.unix_timestamp;
        let room = &mut ctx.accounts.room;
        room.creator = creator;
        room.room_id = room_id;
        room.bump = ctx.bumps.room;
        room.status = RoomStatus::Open;
        room.stake = stake;
        room.rake_bps = cfg.rake_bps;
        room.oracle_queue = cfg.oracle_queue;
        room.turn_timeout_secs = cfg.turn_timeout_secs;
        room.vrf_retry_secs = cfg.vrf_retry_secs;
        room.vrf_abort_secs = cfg.vrf_abort_secs;
        room.max_players = max_players;
        room.allowlist = allowlist;
        room.join_deadline = now + cfg.join_timeout_secs;
        room.pot = stake;
        room.players = vec![new_player(creator, session, seed_root)];
        room.direction = 1;
        room.phase = TurnPhase::Normal;

        emit!(RoomCreated { room: room.key(), creator, stake, max_players });
        Ok(())
    }

    /// Joins an open room and deposits the stake. The join that fills the room
    /// starts the game by requesting the deal randomness (joiner pays the VRF fee).
    pub fn join_room(ctx: Context<JoinRoom>, seed_root: [u8; 32], session: Pubkey) -> Result<()> {
        let player = ctx.accounts.player.key();
        let now = Clock::get()?.unix_timestamp;
        {
            let room = &ctx.accounts.room;
            require!(room.status == RoomStatus::Open, CardpotError::RoomNotOpen);
            require!(now <= room.join_deadline, CardpotError::JoinDeadlinePassed);
            require!(room.players.len() < room.max_players as usize, CardpotError::RoomFull);
            require!(room.allowlist.is_empty() || room.allowlist.contains(&player), CardpotError::NotAllowed);
            require!(session != player, CardpotError::WrongAccount);
            // Keys must be unambiguous, otherwise a player could hijack another's seat lookup.
            for p in &room.players {
                require!(p.wallet != player && p.session != player, CardpotError::AlreadyJoined);
                if session != Pubkey::default() {
                    require!(p.wallet != session && p.session != session, CardpotError::WrongAccount);
                }
            }
        }

        let stake = ctx.accounts.room.stake;
        deposit(&ctx.accounts.system_program, &ctx.accounts.player, ctx.accounts.room.to_account_info(), stake)?;

        let room_key = ctx.accounts.room.key();
        let room = &mut ctx.accounts.room;
        room.pot = room.pot.checked_add(stake).ok_or(CardpotError::Overflow)?;
        room.players.push(new_player(player, session, seed_root));
        emit!(PlayerJoined { room: room_key, player, seat: room.players.len() as u8 - 1 });

        if room.players.len() == room.max_players as usize {
            room.status = RoomStatus::Active;
            let nonce = begin_request(room, PendingKind::Deal, now);
            let queue = room.oracle_queue;
            let ix = vrf_request_ix(player, queue, room_key, nonce);
            ctx.accounts.invoke_signed_vrf(&ctx.accounts.player.to_account_info(), &ix)?;
            emit!(GameStarted { room: room_key, players: ctx.accounts.room.players.len() as u8 });
        }
        Ok(())
    }

    /// Leaves a room that hasn't started and gets the stake back.
    /// The last player leaving closes the room (rent goes back to the creator).
    pub fn leave_room(ctx: Context<LeaveRoom>) -> Result<()> {
        let wallet = ctx.accounts.player.key();
        let room = &mut ctx.accounts.room;
        require!(room.status == RoomStatus::Open, CardpotError::RoomNotOpen);
        let seat = room.players.iter().position(|p| p.wallet == wallet).ok_or(CardpotError::WalletRequired)?;
        let stake = room.stake;
        room.players.remove(seat);
        room.pot -= stake;
        room.sub_lamports(stake)?;
        ctx.accounts.player.add_lamports(stake)?;
        if room.players.is_empty() {
            room.close(ctx.accounts.creator.to_account_info())?;
        }
        Ok(())
    }

    /// Permissionless refund + close for rooms that can no longer be played:
    /// * `Open` past its join deadline: every player gets their stake back.
    /// * `Active` with randomness stuck for `vrf_abort_secs`: the pot is split
    ///   equally among the players still alive, with no rake.
    ///
    /// `remaining_accounts` must be the wallets being paid, in seat order.
    pub fn refund_room<'info>(ctx: Context<'info, RefundRoom<'info>>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let room = &mut ctx.accounts.room;
        let payees: Vec<Pubkey> = match room.status {
            RoomStatus::Open => {
                require!(now > room.join_deadline, CardpotError::JoinDeadlineNotPassed);
                room.players.iter().map(|p| p.wallet).collect()
            }
            RoomStatus::Active => {
                let p = room.pending.ok_or(CardpotError::NoPendingRandomness)?;
                require!(now >= p.requested_at + room.vrf_abort_secs, CardpotError::TooEarly);
                room.players.iter().filter(|p| p.alive).map(|p| p.wallet).collect()
            }
            RoomStatus::Finished => return err!(CardpotError::GameNotActive),
        };
        require!(ctx.remaining_accounts.len() == payees.len(), CardpotError::WrongAccount);

        let share = room.pot / payees.len() as u64;
        let dust = room.pot - share * payees.len() as u64;
        for (i, (acc, key)) in ctx.remaining_accounts.iter().zip(payees.iter()).enumerate() {
            require_keys_eq!(acc.key(), *key, CardpotError::WrongAccount);
            let amount = if i == 0 { share + dust } else { share };
            room.sub_lamports(amount)?;
            acc.add_lamports(amount)?;
        }
        room.pot = 0;
        emit!(RoomRefunded { room: room.key() });
        room.close(ctx.accounts.creator.to_account_info())
    }

    // ------------------------------------------------------------------- game

    /// Plays the hand card in `slot`, proven by revealing its seed + Merkle proof.
    /// `color` (0-3) is required for wild cards and ignored otherwise.
    pub fn play_card(
        ctx: Context<GameAction>,
        slot: u8,
        seed: [u8; 32],
        proof: Vec<[u8; 32]>,
        color: u8,
    ) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let signer = ctx.accounts.player.key();
        let room_key = ctx.accounts.room.key();
        let room = &mut ctx.accounts.room;
        let seat = turn_seat(room, &signer)?;
        let hs = *room.players[seat as usize].hand.get(slot as usize).ok_or(CardpotError::InvalidSlot)?;
        if let TurnPhase::Drew { draw_index } = room.phase {
            require!(hs.draw_index == draw_index, CardpotError::MustPlayDrawnCard);
        }
        require!(
            verify_seed(&room.players[seat as usize].seed_root, hs.draw_index, &seed, &proof),
            CardpotError::InvalidSeedProof
        );
        let card = card_for(&seed, &hs.rand, hs.draw_index);
        require!(can_play(card, room.top_card(), room.active_color), CardpotError::IllegalPlay);
        let active_color = if card.is_wild() {
            require!(color < WILD_COLOR, CardpotError::InvalidColor);
            color
        } else {
            card.color
        };

        room.players[seat as usize].hand.swap_remove(slot as usize);
        room.top = card.encode();
        room.active_color = active_color;
        let left = room.players[seat as usize].hand.len();
        emit!(CardPlayed { room: room_key, seat, card: card.encode(), active_color, cards_left: left as u8 });

        if left == 0 {
            room.finish(seat);
            emit!(GameFinished { room: room_key, winner: signer_wallet(room, seat) });
            return Ok(());
        }

        match card.kind {
            SKIP => {
                let next = room.next_seat(seat, 2);
                room.start_turn(next, now);
            }
            REVERSE => {
                room.direction = -room.direction;
                // Official 2-player rule: Reverse acts like Skip.
                let next = if room.alive_count() == 2 { seat } else { room.next_seat(seat, 1) };
                room.start_turn(next, now);
            }
            DRAW_TWO | WILD_DRAW_FOUR => {
                let victim = room.next_seat(seat, 1);
                let count = if card.kind == DRAW_TWO { 2 } else { 4 };
                room.phase = TurnPhase::Normal;
                let nonce = begin_request(room, PendingKind::Penalty { seat: victim, count }, now);
                let ix = vrf_request_ix(signer, room.oracle_queue, room_key, nonce);
                ctx.accounts.invoke_signed_vrf(&ctx.accounts.player.to_account_info(), &ix)?;
            }
            _ => {
                let next = room.next_seat(seat, 1);
                room.start_turn(next, now);
            }
        }
        Ok(())
    }

    /// Draws one card (allowed even when holding a playable card, per official rules).
    /// After the randomness arrives the player may play that card or pass.
    pub fn draw_card(ctx: Context<GameAction>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let signer = ctx.accounts.player.key();
        let room_key = ctx.accounts.room.key();
        let room = &mut ctx.accounts.room;
        let seat = turn_seat(room, &signer)?;
        require!(room.phase == TurnPhase::Normal, CardpotError::CannotDraw);
        let nonce = begin_request(room, PendingKind::Voluntary { seat }, now);
        let ix = vrf_request_ix(signer, room.oracle_queue, room_key, nonce);
        ctx.accounts.invoke_signed_vrf(&ctx.accounts.player.to_account_info(), &ix)?;
        Ok(())
    }

    /// Ends the turn after drawing a card you don't want to (or can't) play.
    pub fn pass_turn(ctx: Context<SimpleAction>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let room = &mut ctx.accounts.room;
        let seat = turn_seat(room, &ctx.accounts.player.key())?;
        require!(matches!(room.phase, TurnPhase::Drew { .. }), CardpotError::CannotPass);
        let next = room.next_seat(seat, 1);
        room.start_turn(next, now);
        Ok(())
    }

    /// Permissionless: eliminates the player on turn once their deadline passed.
    /// Their stake stays in the pot. The last player standing wins.
    pub fn claim_timeout(ctx: Context<SimpleAction>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let room_key = ctx.accounts.room.key();
        let room = &mut ctx.accounts.room;
        require!(room.status == RoomStatus::Active, CardpotError::GameNotActive);
        require!(room.pending.is_none(), CardpotError::RandomnessPending);
        require!(now > room.turn_deadline, CardpotError::DeadlineNotReached);
        let seat = room.turn;
        emit!(PlayerEliminated { room: room_key, seat });
        if room.eliminate(seat) {
            let winner = room.winner.unwrap();
            emit!(GameFinished { room: room_key, winner });
        } else {
            let next = room.next_seat(seat, 1);
            room.start_turn(next, now);
        }
        Ok(())
    }

    /// Permissionless: re-requests randomness if the oracle hasn't answered in time.
    pub fn retry_randomness(ctx: Context<GameAction>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let signer = ctx.accounts.player.key();
        let room_key = ctx.accounts.room.key();
        let room = &mut ctx.accounts.room;
        require!(room.status == RoomStatus::Active, CardpotError::GameNotActive);
        let p = room.pending.ok_or(CardpotError::NoPendingRandomness)?;
        // Rate-limited so nobody can keep invalidating in-flight answers.
        require!(now >= p.retried_at + room.vrf_retry_secs, CardpotError::TooEarly);
        room.nonce = room.nonce.wrapping_add(1);
        // Keep the original `requested_at` so the abort timer isn't reset.
        room.pending = Some(Pending { nonce: room.nonce, retried_at: now, ..p });
        let ix = vrf_request_ix(signer, room.oracle_queue, room_key, room.nonce);
        ctx.accounts.invoke_signed_vrf(&ctx.accounts.player.to_account_info(), &ix)?;
        Ok(())
    }

    /// VRF callback. Only the VRF program (via its scoped identity PDA) can call it.
    /// Stale callbacks (superseded by a retry) are ignored.
    pub fn consume_randomness(ctx: Context<ConsumeRandomness>, randomness: [u8; 32], nonce: u32) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let room_key = ctx.accounts.room.key();
        let room = &mut ctx.accounts.room;
        let Some(p) = room.pending else { return Ok(()) };
        if room.status != RoomStatus::Active || p.nonce != nonce {
            return Ok(());
        }
        let count = match p.kind {
            PendingKind::Deal => INITIAL_HAND,
            PendingKind::Penalty { count, .. } => count,
            PendingKind::Voluntary { .. } => 1,
        };
        room.apply_randomness(p.kind, &randomness, now);
        emit!(RandomnessApplied { room: room_key, nonce, cards_each: count });
        if room.status == RoomStatus::Finished {
            emit!(GameFinished { room: room_key, winner: room.winner.unwrap() });
        }
        Ok(())
    }

    // ---------------------------------------------------------------- payout

    /// Permissionless: pays the rake to the treasury and the rest of the pot to
    /// the winner, then closes the room (rent back to the creator).
    pub fn settle(ctx: Context<Settle>) -> Result<()> {
        let room = &mut ctx.accounts.room;
        require!(room.status == RoomStatus::Finished, CardpotError::GameNotFinished);
        let pot = room.pot;
        let rake = ((pot as u128 * room.rake_bps as u128) / 10_000) as u64;
        let payout = pot - rake;
        room.pot = 0;
        room.sub_lamports(pot)?;
        if rake > 0 {
            ctx.accounts.treasury.add_lamports(rake)?;
        }
        ctx.accounts.winner.add_lamports(payout)?;
        emit!(Settled { room: room.key(), winner: ctx.accounts.winner.key(), payout, rake });
        room.close(ctx.accounts.creator.to_account_info())
    }
}

// --------------------------------------------------------------------- helpers

fn new_player(wallet: Pubkey, session: Pubkey, seed_root: [u8; 32]) -> PlayerState {
    PlayerState { wallet, session, seed_root, draws_used: 0, alive: true, hand: Vec::new() }
}

fn signer_wallet(room: &Room, seat: u8) -> Pubkey {
    room.players[seat as usize].wallet
}

/// Checks the game is running, nothing is pending and the signer is on turn.
fn turn_seat(room: &Room, signer: &Pubkey) -> Result<u8> {
    require!(room.status == RoomStatus::Active, CardpotError::GameNotActive);
    require!(room.pending.is_none(), CardpotError::RandomnessPending);
    let seat = room.seat_of(signer).ok_or(CardpotError::NotAPlayer)?;
    require!(seat == room.turn, CardpotError::NotYourTurn);
    Ok(seat)
}

fn begin_request(room: &mut Room, kind: PendingKind, now: i64) -> u32 {
    room.nonce = room.nonce.wrapping_add(1);
    room.pending = Some(Pending { nonce: room.nonce, kind, requested_at: now, retried_at: now });
    room.nonce
}

fn vrf_request_ix(payer: Pubkey, oracle_queue: Pubkey, room: Pubkey, nonce: u32) -> VrfInstruction {
    create_request_randomness_ix_const(
        RequestRandomnessParams {
            payer,
            oracle_queue,
            callback_program_id: crate::ID,
            callback_discriminator: instruction::ConsumeRandomness::DISCRIMINATOR.to_vec(),
            caller_seed: hashv(&[b"cardpot:vrf".as_slice(), room.as_ref(), &nonce.to_le_bytes()]).to_bytes(),
            accounts_metas: Some(vec![SerializableAccountMeta { pubkey: room, is_signer: false, is_writable: true }]),
            callback_args: Some(nonce.to_le_bytes().to_vec()),
        },
        PROGRAM_IDENTITY,
    )
}

fn deposit<'info>(
    system_program: &Program<'info, System>,
    from: &Signer<'info>,
    to: AccountInfo<'info>,
    amount: u64,
) -> Result<()> {
    system_program::transfer(
        CpiContext::new(system_program.key(), Transfer { from: from.to_account_info(), to }),
        amount,
    )
}

// -------------------------------------------------------------------- accounts

#[derive(Accounts)]
pub struct InitConfig<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()) @ CardpotError::WrongAccount)]
    pub program: Program<'info, crate::program::Cardpot>,
    #[account(constraint = program_data.upgrade_authority_address == Some(admin.key()) @ CardpotError::WrongAccount)]
    pub program_data: Account<'info, ProgramData>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct UpdateConfig<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin)]
    pub config: Account<'info, Config>,
}

#[derive(Accounts)]
#[instruction(room_id: u64)]
pub struct CreateRoom<'info> {
    #[account(mut)]
    pub creator: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(
        init,
        payer = creator,
        space = 8 + Room::INIT_SPACE,
        seeds = [ROOM_SEED, creator.key().as_ref(), &room_id.to_le_bytes()],
        bump
    )]
    pub room: Account<'info, Room>,
    pub system_program: Program<'info, System>,
}

#[vrf]
#[derive(Accounts)]
pub struct JoinRoom<'info> {
    #[account(mut)]
    pub player: Signer<'info>,
    #[account(mut)]
    pub room: Account<'info, Room>,
    /// CHECK: must be the oracle queue snapshotted into the room.
    #[account(mut, address = room.oracle_queue @ CardpotError::WrongAccount)]
    pub oracle_queue: UncheckedAccount<'info>,
    /// CHECK: this program's identity PDA (signs the VRF request).
    #[account(address = PROGRAM_IDENTITY @ CardpotError::WrongAccount)]
    pub program_identity: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct LeaveRoom<'info> {
    #[account(mut)]
    pub player: Signer<'info>,
    #[account(mut)]
    pub room: Account<'info, Room>,
    /// CHECK: rent receiver if the room closes.
    #[account(mut, address = room.creator @ CardpotError::WrongAccount)]
    pub creator: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct RefundRoom<'info> {
    #[account(mut)]
    pub room: Account<'info, Room>,
    /// CHECK: rent receiver.
    #[account(mut, address = room.creator @ CardpotError::WrongAccount)]
    pub creator: UncheckedAccount<'info>,
}

/// Turn actions that may request randomness. Signer: wallet or session key.
#[vrf]
#[derive(Accounts)]
pub struct GameAction<'info> {
    #[account(mut)]
    pub player: Signer<'info>,
    #[account(mut)]
    pub room: Account<'info, Room>,
    /// CHECK: must be the oracle queue snapshotted into the room.
    #[account(mut, address = room.oracle_queue @ CardpotError::WrongAccount)]
    pub oracle_queue: UncheckedAccount<'info>,
    /// CHECK: this program's identity PDA (signs the VRF request).
    #[account(address = PROGRAM_IDENTITY @ CardpotError::WrongAccount)]
    pub program_identity: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct SimpleAction<'info> {
    pub player: Signer<'info>,
    #[account(mut)]
    pub room: Account<'info, Room>,
}

#[derive(Accounts)]
pub struct ConsumeRandomness<'info> {
    #[account(address = VRF_IDENTITY @ CardpotError::WrongAccount)]
    pub vrf_program_identity: Signer<'info>,
    #[account(mut)]
    pub room: Account<'info, Room>,
}

#[derive(Accounts)]
pub struct Settle<'info> {
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Account<'info, Config>,
    #[account(mut)]
    pub room: Account<'info, Room>,
    /// CHECK: checked against the recorded winner.
    #[account(mut, constraint = room.winner == Some(winner.key()) @ CardpotError::WrongAccount)]
    pub winner: UncheckedAccount<'info>,
    /// CHECK: the current treasury from Config (not snapshotted, so the admin can
    /// repoint it if the wallet is ever closed). Must already be rent-exempt.
    #[account(mut, address = config.treasury @ CardpotError::WrongAccount)]
    pub treasury: UncheckedAccount<'info>,
    /// CHECK: rent receiver.
    #[account(mut, address = room.creator @ CardpotError::WrongAccount)]
    pub creator: UncheckedAccount<'info>,
}

// ---------------------------------------------------------------------- events

#[event]
pub struct RoomCreated {
    pub room: Pubkey,
    pub creator: Pubkey,
    pub stake: u64,
    pub max_players: u8,
}

#[event]
pub struct PlayerJoined {
    pub room: Pubkey,
    pub player: Pubkey,
    pub seat: u8,
}

#[event]
pub struct GameStarted {
    pub room: Pubkey,
    pub players: u8,
}

#[event]
pub struct CardPlayed {
    pub room: Pubkey,
    pub seat: u8,
    pub card: u8,
    pub active_color: u8,
    pub cards_left: u8,
}

#[event]
pub struct RandomnessApplied {
    pub room: Pubkey,
    pub nonce: u32,
    pub cards_each: u8,
}

#[event]
pub struct PlayerEliminated {
    pub room: Pubkey,
    pub seat: u8,
}

#[event]
pub struct GameFinished {
    pub room: Pubkey,
    pub winner: Pubkey,
}

#[event]
pub struct Settled {
    pub room: Pubkey,
    pub winner: Pubkey,
    pub payout: u64,
    pub rake: u64,
}

#[event]
pub struct RoomRefunded {
    pub room: Pubkey,
}
