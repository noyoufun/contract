use anchor_lang::prelude::*;

use crate::cards::*;

pub const MAX_PLAYERS: usize = 4;
pub const MIN_PLAYERS: u8 = 2;
/// Hard cap on hand size so the room account has a fixed size.
/// A player who would exceed it is eliminated (practically never happens).
pub const MAX_HAND: usize = 48;
pub const INITIAL_HAND: u8 = 7;
pub const MAX_RAKE_BPS: u16 = 2_000;

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    pub treasury: Pubkey,
    /// MagicBlock VRF oracle queue rooms must use.
    pub oracle_queue: Pubkey,
    pub rake_bps: u16,
    pub min_stake: u64,
    pub turn_timeout_secs: i64,
    pub join_timeout_secs: i64,
    /// After this long without a VRF callback, anyone may re-request randomness.
    pub vrf_retry_secs: i64,
    /// After this long without a VRF callback, the game may be aborted and the pot split.
    pub vrf_abort_secs: i64,
    pub paused: bool,
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub enum RoomStatus {
    /// Waiting for players; stakes refundable.
    Open,
    /// Game in progress; stakes locked.
    Active,
    /// A winner exists; waiting for `settle`.
    Finished,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub enum TurnPhase {
    /// The player on turn may play any legal card or draw.
    Normal,
    /// The player on turn drew a card voluntarily; they may play only that
    /// card (identified by its draw index) or pass.
    Drew { draw_index: u16 },
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub enum PendingKind {
    /// Initial deal and starting card.
    Deal,
    /// Draw Two / Wild Draw Four victim; their turn is skipped afterwards.
    Penalty { seat: u8, count: u8 },
    /// Player on turn chose to draw one card.
    Voluntary { seat: u8 },
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub struct Pending {
    pub nonce: u32,
    pub kind: PendingKind,
    /// First request time; the abort window counts from here.
    pub requested_at: i64,
    /// Last (re)request time; retries are rate-limited from here.
    pub retried_at: i64,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, Debug, InitSpace)]
pub struct HandSlot {
    pub draw_index: u16,
    pub rand: [u8; 16],
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, PartialEq, Eq, Debug, InitSpace)]
pub struct PlayerState {
    pub wallet: Pubkey,
    /// Optional session key allowed to act for `wallet` during the game
    /// (`Pubkey::default()` = none). It can never withdraw or leave.
    pub session: Pubkey,
    pub seed_root: [u8; 32],
    pub draws_used: u16,
    pub alive: bool,
    #[max_len(MAX_HAND)]
    pub hand: Vec<HandSlot>,
}

#[account]
#[derive(InitSpace)]
pub struct Room {
    pub creator: Pubkey,
    pub room_id: u64,
    pub bump: u8,
    pub status: RoomStatus,

    // Settings snapshotted from Config at creation so they can't change mid-game.
    pub stake: u64,
    pub rake_bps: u16,
    pub oracle_queue: Pubkey,
    pub turn_timeout_secs: i64,
    pub vrf_retry_secs: i64,
    pub vrf_abort_secs: i64,

    pub max_players: u8,
    /// Empty = public room. Otherwise only these wallets may join
    /// (used for private rooms and for off-chain matchmaking).
    #[max_len(MAX_PLAYERS)]
    pub allowlist: Vec<Pubkey>,
    pub join_deadline: i64,
    pub pot: u64,
    #[max_len(MAX_PLAYERS)]
    pub players: Vec<PlayerState>,

    // Game state.
    pub turn: u8,
    /// +1 = clockwise (seat order), -1 = counter-clockwise.
    pub direction: i8,
    pub top: u8,
    pub active_color: u8,
    pub phase: TurnPhase,
    pub turn_deadline: i64,
    pub pending: Option<Pending>,
    pub nonce: u32,
    pub winner: Option<Pubkey>,
}

impl Room {
    pub fn seat_of(&self, signer: &Pubkey) -> Option<u8> {
        self.players
            .iter()
            .position(|p| p.wallet == *signer || (p.session != Pubkey::default() && p.session == *signer))
            .map(|i| i as u8)
    }

    pub fn alive_count(&self) -> usize {
        self.players.iter().filter(|p| p.alive).count()
    }

    /// The seat `steps` alive players away from `from` in the current direction.
    /// `from` itself may be eliminated.
    pub fn next_seat(&self, from: u8, steps: u8) -> u8 {
        let n = self.players.len() as i16;
        let mut seat = from as i16;
        let mut remaining = steps;
        while remaining > 0 {
            seat = (seat + self.direction as i16).rem_euclid(n);
            if self.players[seat as usize].alive {
                remaining -= 1;
            }
        }
        seat as u8
    }

    pub fn top_card(&self) -> Card {
        Card::decode(self.top)
    }

    pub fn start_turn(&mut self, seat: u8, now: i64) {
        self.turn = seat;
        self.phase = TurnPhase::Normal;
        self.turn_deadline = now + self.turn_timeout_secs;
    }

    pub fn finish(&mut self, seat: u8) {
        self.status = RoomStatus::Finished;
        self.winner = Some(self.players[seat as usize].wallet);
        self.pending = None;
    }

    /// Eliminates a seat. Returns true if that ended the game.
    pub fn eliminate(&mut self, seat: u8) -> bool {
        let p = &mut self.players[seat as usize];
        p.alive = false;
        p.hand.clear();
        if self.alive_count() == 1 {
            let last = self.players.iter().position(|p| p.alive).unwrap() as u8;
            self.finish(last);
            return true;
        }
        false
    }

    /// Gives `count` hidden cards to `seat`. Returns `Err(())` if the player
    /// overflowed their hand or seed tree (caller must eliminate them).
    pub fn give_cards(&mut self, seat: u8, count: u8, vrf: &[u8; 32]) -> core::result::Result<Option<u16>, ()> {
        let p = &mut self.players[seat as usize];
        let mut last = None;
        for _ in 0..count {
            if p.hand.len() >= MAX_HAND || p.draws_used >= MAX_DRAWS {
                return Err(());
            }
            let draw_index = p.draws_used;
            p.hand.push(HandSlot { draw_index, rand: slot_rand(vrf, seat, draw_index) });
            p.draws_used += 1;
            last = Some(draw_index);
        }
        Ok(last)
    }

    /// Applies fulfilled VRF randomness to the pending request.
    pub fn apply_randomness(&mut self, kind: PendingKind, vrf: &[u8; 32], now: i64) {
        self.pending = None;
        match kind {
            PendingKind::Deal => self.deal(vrf, now),
            PendingKind::Penalty { seat, count } => {
                if self.give_cards(seat, count, vrf).is_err() && self.eliminate(seat) {
                    return;
                }
                // Official rule: the victim draws and loses their turn.
                let next = self.next_seat(seat, 1);
                self.start_turn(next, now);
            }
            PendingKind::Voluntary { seat } => match self.give_cards(seat, 1, vrf) {
                Ok(Some(draw_index)) => {
                    self.phase = TurnPhase::Drew { draw_index };
                    self.turn_deadline = now + self.turn_timeout_secs;
                }
                _ => {
                    if !self.eliminate(seat) {
                        let next = self.next_seat(seat, 1);
                        self.start_turn(next, now);
                    }
                }
            },
        }
    }

    /// Deals 7 cards each and resolves the starting card per official rules.
    /// The last seat is the "dealer"; play starts at seat 0 (dealer's left).
    fn deal(&mut self, vrf: &[u8; 32], now: i64) {
        for seat in 0..self.players.len() as u8 {
            // Can't overflow: fresh hands.
            let _ = self.give_cards(seat, INITIAL_HAND, vrf);
        }
        let top = starting_card(vrf);
        self.top = top.encode();
        self.active_color = top.color; // WILD_COLOR for Wild => first player may play anything
        self.direction = 1;
        let dealer = self.players.len() as u8 - 1;
        let first = match top.kind {
            // First player is skipped.
            SKIP => 1 % self.players.len() as u8,
            // Dealer plays first and direction is reversed.
            REVERSE => {
                self.direction = -1;
                dealer
            }
            // First player draws two (from the same randomness) and is skipped.
            DRAW_TWO => {
                let extra = solana_sha256_hasher::hashv(&[b"cardpot:deal-d2".as_slice(), vrf]).to_bytes();
                let _ = self.give_cards(0, 2, &extra);
                1 % self.players.len() as u8
            }
            _ => 0,
        };
        self.start_turn(first, now);
    }
}
