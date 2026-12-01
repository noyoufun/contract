//! End-to-end tests on LiteSVM.
//!
//! The real MagicBlock VRF program and oracle queue (dumped from devnet into
//! `tests/fixtures`) receive the randomness requests. The oracle's fulfillment
//! is simulated by sending `consume_randomness` signed by the scoped VRF
//! identity PDA (signature verification is disabled in the test VM so a PDA
//! can appear as a signer, exactly as it does when the VRF program invokes it).

use {
    anchor_lang::{prelude::Pubkey, AccountDeserialize, InstructionData, Space, ToAccountMetas},
    base64::Engine,
    cardpot::{cards::*, state::*, ConfigArgs},
    ephemeral_rollups_sdk::vrf::consts as vrf_consts,
    litesvm::LiteSVM,
    solana_account::Account,
    solana_address::Address,
    solana_clock::Clock,
    solana_instruction::{AccountMeta, Instruction},
    solana_keypair::Keypair,
    solana_message::{Message, VersionedMessage},
    solana_signature::Signature,
    solana_signer::Signer,
    solana_transaction::versioned::VersionedTransaction,
};

const SOL: u64 = 1_000_000_000;
const STAKE: u64 = SOL / 10;
const RAKE_BPS: u16 = 500;

// ------------------------------------------------------------------ helpers

fn a(p: &Pubkey) -> Address {
    Address::new_from_array(p.to_bytes())
}

fn pk(a: &Address) -> Pubkey {
    Pubkey::new_from_array(a.to_bytes())
}

fn vrf_pk(p: ephemeral_rollups_sdk::vrf::Pubkey) -> Pubkey {
    Pubkey::new_from_array(p.to_bytes())
}

fn ix(data: Vec<u8>, metas: Vec<anchor_lang::prelude::AccountMeta>) -> Instruction {
    Instruction {
        program_id: a(&cardpot::ID),
        accounts: metas
            .iter()
            .map(|m| AccountMeta { pubkey: a(&m.pubkey), is_signer: m.is_signer, is_writable: m.is_writable })
            .collect(),
        data,
    }
}

fn config_pda() -> Pubkey {
    Pubkey::find_program_address(&[cardpot::CONFIG_SEED], &cardpot::ID).0
}

fn room_pda(creator: &Pubkey, id: u64) -> Pubkey {
    Pubkey::find_program_address(&[cardpot::ROOM_SEED, creator.as_ref(), &id.to_le_bytes()], &cardpot::ID).0
}

fn queue() -> Pubkey {
    vrf_pk(vrf_consts::DEFAULT_QUEUE)
}

fn sha(parts: &[&[u8]]) -> [u8; 32] {
    solana_sha256_hasher::hashv(parts).to_bytes()
}

struct Player {
    kp: Keypair,
    /// Optional session key that signs game moves instead of the wallet.
    session: Option<Keypair>,
    seeds: Vec<[u8; 32]>,
    levels: Vec<Vec<[u8; 32]>>,
}

impl Player {
    fn key(&self) -> Pubkey {
        pk(&self.kp.pubkey())
    }

    fn root(&self) -> [u8; 32] {
        self.levels.last().unwrap()[0]
    }

    fn session_key(&self) -> Pubkey {
        self.session.as_ref().map(|s| pk(&s.pubkey())).unwrap_or_default()
    }

    /// Whoever signs this player's moves.
    fn actor(&self) -> &Keypair {
        self.session.as_ref().unwrap_or(&self.kp)
    }

    /// The player's private view of their hand: (slot, card, draw_index).
    fn hand(&self, room: &Room, seat: usize) -> Vec<(u8, Card, u16)> {
        room.players[seat]
            .hand
            .iter()
            .enumerate()
            .map(|(i, s)| (i as u8, card_for(&self.seeds[s.draw_index as usize], &s.rand, s.draw_index), s.draw_index))
            .collect()
    }
}

struct Env {
    svm: LiteSVM,
    admin: Keypair,
    treasury: Keypair,
    cranker: Keypair,
    rng: u64,
}

impl Env {
    fn new() -> Self {
        let mut svm = LiteSVM::new().with_sigverify(false);
        svm.add_program(a(&cardpot::ID), include_bytes!("../../../target/deploy/cardpot.so")).unwrap();
        svm.add_program(a(&vrf_pk(vrf_consts::VRF_PROGRAM_ID)), include_bytes!("fixtures/vrf.so")).unwrap();

        // Oracle queue account, as dumped from devnet.
        let q: serde_json::Value = serde_json::from_str(include_str!("fixtures/queue.json")).unwrap();
        let data = base64::engine::general_purpose::STANDARD
            .decode(q["account"]["data"][0].as_str().unwrap())
            .unwrap();
        svm.set_account(
            a(&queue()),
            Account {
                lamports: q["account"]["lamports"].as_u64().unwrap(),
                data,
                owner: a(&vrf_pk(vrf_consts::VRF_PROGRAM_ID)),
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();

        let admin = Keypair::new();
        let treasury = Keypair::new();
        let cranker = Keypair::new();
        for k in [&admin, &treasury, &cranker] {
            svm.airdrop(&k.pubkey(), 10 * SOL).unwrap();
        }

        // LiteSVM deploys with no upgrade authority; make `admin` the upgrade authority.
        let pd = program_data();
        let mut acc = svm.get_account(&a(&pd)).unwrap();
        acc.data[12] = 1;
        acc.data[13..45].copy_from_slice(&admin.pubkey().to_bytes());
        svm.set_account(a(&pd), acc).unwrap();

        let mut env = Env { svm, admin, treasury, cranker, rng: 0 };
        let admin_kp = env.admin.insecure_clone();
        env.send(&[env.init_config_ix(&admin_kp)], &[&admin_kp]).unwrap();
        env
    }

    fn config_args(&self) -> ConfigArgs {
        ConfigArgs {
            treasury: pk(&self.treasury.pubkey()),
            oracle_queue: queue(),
            rake_bps: RAKE_BPS,
            min_stake: SOL / 100,
            turn_timeout_secs: 30,
            join_timeout_secs: 600,
            vrf_retry_secs: 30,
            vrf_abort_secs: 3600,
            paused: false,
        }
    }

    fn init_config_ix(&self, admin: &Keypair) -> Instruction {
        ix(
            cardpot::instruction::InitConfig { args: self.config_args() }.data(),
            cardpot::accounts::InitConfig {
                admin: pk(&admin.pubkey()),
                config: config_pda(),
                program: cardpot::ID,
                program_data: program_data(),
                system_program: anchor_lang::system_program::ID,
            }
            .to_account_metas(None),
        )
    }

    fn send(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> Result<(), String> {
        self.svm.expire_blockhash();
        let msg = Message::new_with_blockhash(ixs, Some(&signers[0].pubkey()), &self.svm.latest_blockhash());
        let tx = VersionedTransaction::try_new(VersionedMessage::Legacy(msg), signers).unwrap();
        self.svm
            .send_transaction(tx)
            .map(|_| ())
            .map_err(|e| format!("{:?}\n{}", e.err, e.meta.logs.join("\n")))
    }

    fn player(&mut self) -> Player {
        let kp = Keypair::new();
        self.svm.airdrop(&kp.pubkey(), 10 * SOL).unwrap();
        let seeds: Vec<[u8; 32]> =
            (0..MAX_DRAWS).map(|i| sha(&[b"test-seed", &kp.pubkey().to_bytes(), &i.to_le_bytes()])).collect();
        let levels = build_seed_tree(&seeds);
        Player { kp, session: None, seeds, levels }
    }

    fn room(&self, key: &Pubkey) -> Room {
        let acc = self.svm.get_account(&a(key)).expect("room account missing");
        Room::try_deserialize(&mut acc.data.as_slice()).unwrap()
    }

    fn exists(&self, key: &Pubkey) -> bool {
        self.svm.get_account(&a(key)).map(|acc| acc.lamports > 0).unwrap_or(false)
    }

    fn balance(&self, key: &Pubkey) -> u64 {
        self.svm.get_account(&a(key)).map(|acc| acc.lamports).unwrap_or(0)
    }

    fn warp(&mut self, secs: i64) {
        let mut c: Clock = self.svm.get_sysvar();
        c.unix_timestamp += secs;
        self.svm.set_sysvar(&c);
    }

    fn next_random(&mut self) -> [u8; 32] {
        self.rng += 1;
        sha(&[b"test-vrf", &self.rng.to_le_bytes()])
    }

    // ---- instructions

    fn create_room(&mut self, creator: &Player, id: u64, max_players: u8, allowlist: Vec<Pubkey>) -> Pubkey {
        let room = room_pda(&creator.key(), id);
        let i = ix(
            cardpot::instruction::CreateRoom {
                room_id: id,
                stake: STAKE,
                max_players,
                allowlist,
                seed_root: creator.root(),
                session: creator.session_key(),
            }
            .data(),
            cardpot::accounts::CreateRoom {
                creator: creator.key(),
                config: config_pda(),
                room,
                system_program: anchor_lang::system_program::ID,
            }
            .to_account_metas(None),
        );
        self.send(&[i], &[&creator.kp]).unwrap();
        room
    }

    fn join(&mut self, p: &Player, room: Pubkey) -> Result<(), String> {
        let i = ix(
            cardpot::instruction::JoinRoom { seed_root: p.root(), session: p.session_key() }.data(),
            cardpot::accounts::JoinRoom {
                player: p.key(),
                room,
                oracle_queue: queue(),
                program_identity: program_identity(),
                vrf_program: vrf_pk(vrf_consts::VRF_PROGRAM_ID),
                slot_hashes: slot_hashes(),
                system_program: anchor_lang::system_program::ID,
            }
            .to_account_metas(None),
        );
        self.send(&[i], &[&p.kp])
    }

    fn game_ix(&self, signer: &Keypair, room: Pubkey, data: Vec<u8>) -> Instruction {
        ix(
            data,
            cardpot::accounts::GameAction {
                player: pk(&signer.pubkey()),
                room,
                oracle_queue: queue(),
                program_identity: program_identity(),
                vrf_program: vrf_pk(vrf_consts::VRF_PROGRAM_ID),
                slot_hashes: slot_hashes(),
                system_program: anchor_lang::system_program::ID,
            }
            .to_account_metas(None),
        )
    }

    fn simple_ix(&self, signer: &Keypair, room: Pubkey, data: Vec<u8>) -> Instruction {
        ix(data, cardpot::accounts::SimpleAction { player: pk(&signer.pubkey()), room }.to_account_metas(None))
    }

    fn play(&mut self, p: &Player, room: Pubkey, slot: u8, draw_index: u16, color: u8) -> Result<(), String> {
        let data = cardpot::instruction::PlayCard {
            slot,
            seed: p.seeds[draw_index as usize],
            proof: seed_proof(&p.levels, draw_index),
            color,
        }
        .data();
        let i = self.game_ix(p.actor(), room, data);
        self.send(&[i], &[p.actor()])
    }

    fn draw(&mut self, p: &Player, room: Pubkey) -> Result<(), String> {
        let i = self.game_ix(p.actor(), room, cardpot::instruction::DrawCard {}.data());
        self.send(&[i], &[p.actor()])
    }

    fn pass(&mut self, p: &Player, room: Pubkey) -> Result<(), String> {
        let i = self.simple_ix(p.actor(), room, cardpot::instruction::PassTurn {}.data());
        self.send(&[i], &[p.actor()])
    }

    fn claim_timeout(&mut self, room: Pubkey) -> Result<(), String> {
        let cranker = self.cranker.insecure_clone();
        let i = self.simple_ix(&cranker, room, cardpot::instruction::ClaimTimeout {}.data());
        self.send(&[i], &[&cranker])
    }

    fn retry(&mut self, room: Pubkey) -> Result<(), String> {
        let cranker = self.cranker.insecure_clone();
        let i = self.game_ix(&cranker, room, cardpot::instruction::RetryRandomness {}.data());
        self.send(&[i], &[&cranker])
    }

    /// Simulates the VRF oracle answering the room's pending request.
    fn fulfill(&mut self, room: Pubkey) -> Result<(), String> {
        let nonce = self.room(&room).pending.expect("nothing pending").nonce;
        let r = self.next_random();
        self.callback(room, r, nonce, scoped_identity())
    }

    fn callback(&mut self, room: Pubkey, randomness: [u8; 32], nonce: u32, identity: Pubkey) -> Result<(), String> {
        let i = ix(
            cardpot::instruction::ConsumeRandomness { randomness, nonce }.data(),
            cardpot::accounts::ConsumeRandomness { vrf_program_identity: identity, room }.to_account_metas(None),
        );
        let cu = Instruction {
            program_id: "ComputeBudget111111111111111111111111111111".parse().unwrap(),
            accounts: vec![],
            data: [vec![2u8], 1_400_000u32.to_le_bytes().to_vec()].concat(),
        };
        self.svm.expire_blockhash();
        let msg = Message::new_with_blockhash(&[cu, i], Some(&self.cranker.pubkey()), &self.svm.latest_blockhash());
        let n = msg.header.num_required_signatures as usize;
        let tx = VersionedTransaction { signatures: vec![Signature::default(); n], message: VersionedMessage::Legacy(msg) };
        self.svm
            .send_transaction(tx)
            .map(|_| ())
            .map_err(|e| format!("{:?}\n{}", e.err, e.meta.logs.join("\n")))
    }

    fn settle(&mut self, room: Pubkey) -> Result<(), String> {
        let r = self.room(&room);
        let i = ix(
            cardpot::instruction::Settle {}.data(),
            cardpot::accounts::Settle {
                config: config_pda(),
                room,
                winner: r.winner.unwrap(),
                treasury: pk(&self.treasury.pubkey()),
                creator: r.creator,
            }
            .to_account_metas(None),
        );
        let cranker = self.cranker.insecure_clone();
        self.send(&[i], &[&cranker])
    }

    fn refund(&mut self, room: Pubkey, payees: &[Pubkey]) -> Result<(), String> {
        let r = self.room(&room);
        let mut metas = cardpot::accounts::RefundRoom { room, creator: r.creator }.to_account_metas(None);
        metas.extend(payees.iter().map(|p| anchor_lang::prelude::AccountMeta::new(*p, false)));
        let i = ix(cardpot::instruction::RefundRoom {}.data(), metas);
        let cranker = self.cranker.insecure_clone();
        self.send(&[i], &[&cranker])
    }

    /// Creates a full room and resolves the deal.
    fn start_game(&mut self, n: usize) -> (Pubkey, Vec<Player>) {
        let players: Vec<Player> = (0..n).map(|_| self.player()).collect();
        let room = self.create_room(&players[0], 1, n as u8, vec![]);
        for p in &players[1..] {
            self.join(p, room).unwrap();
        }
        let r = self.room(&room);
        assert_eq!(r.status, RoomStatus::Active);
        assert!(matches!(r.pending.unwrap().kind, PendingKind::Deal));
        self.fulfill(room).unwrap();
        (room, players)
    }

    /// Plays one action for whoever is on turn using a simple strategy.
    /// Returns true when the game is over.
    fn bot_step(&mut self, room: Pubkey, players: &[Player]) -> bool {
        let r = self.room(&room);
        if r.status == RoomStatus::Finished {
            return true;
        }
        if r.pending.is_some() {
            self.fulfill(room).unwrap();
            return false;
        }
        let seat = r.turn as usize;
        let p = &players[seat];
        let hand = p.hand(&r, seat);
        let top = r.top_card();
        let candidate = match r.phase {
            TurnPhase::Drew { draw_index } => hand.iter().find(|(_, _, d)| *d == draw_index).copied(),
            TurnPhase::Normal => hand.iter().copied().find(|(_, c, _)| can_play(*c, top, r.active_color)),
        };
        match (candidate, r.phase) {
            (Some((slot, card, d)), _) if can_play(card, top, r.active_color) => {
                let color = hand.iter().find(|(_, c, _)| !c.is_wild()).map(|(_, c, _)| c.color).unwrap_or(RED);
                self.play(p, room, slot, d, color).unwrap();
            }
            (_, TurnPhase::Drew { .. }) => self.pass(p, room).unwrap(),
            (_, TurnPhase::Normal) => self.draw(p, room).unwrap(),
        }
        false
    }

    fn play_out(&mut self, room: Pubkey, players: &[Player]) {
        for _ in 0..2_000 {
            if self.bot_step(room, players) {
                return;
            }
        }
        panic!("game did not finish");
    }
}

fn program_data() -> Pubkey {
    let loader: Pubkey = "BPFLoaderUpgradeab1e11111111111111111111111".parse().unwrap();
    Pubkey::find_program_address(&[cardpot::ID.as_ref()], &loader).0
}

fn slot_hashes() -> Pubkey {
    "SysvarS1otHashes111111111111111111111111111".parse().unwrap()
}

fn program_identity() -> Pubkey {
    Pubkey::find_program_address(&[b"identity"], &cardpot::ID).0
}

fn scoped_identity() -> Pubkey {
    Pubkey::new_from_array(vrf_consts::scoped_vrf_identity_const(&ephemeral_rollups_sdk::vrf::Pubkey::new_from_array(cardpot::ID.to_bytes())).0)
}

// -------------------------------------------------------------------- tests

#[test]
fn config_requires_upgrade_authority() {
    let mut env = Env::new();
    // Already initialized by the real admin; a stranger can't re-init or update it.
    let stranger = Keypair::new();
    env.svm.airdrop(&stranger.pubkey(), SOL).unwrap();
    let i = env.init_config_ix(&stranger);
    assert!(env.send(&[i], &[&stranger]).is_err());

    let mut args = env.config_args();
    args.rake_bps = 9_000;
    let upd = |who: &Keypair, args: ConfigArgs| {
        ix(
            cardpot::instruction::UpdateConfig { args, new_admin: None }.data(),
            cardpot::accounts::UpdateConfig { admin: pk(&who.pubkey()), config: config_pda() }.to_account_metas(None),
        )
    };
    let e = env.send(&[upd(&stranger, env.config_args())], &[&stranger]).unwrap_err();
    assert!(e.contains("ConstraintHasOne"), "{e}");
    let admin = env.admin.insecure_clone();
    let e = env.send(&[upd(&admin, args)], &[&admin]).unwrap_err();
    assert!(e.contains("RakeTooHigh"), "{e}");
}

#[test]
fn two_player_game_pays_winner_minus_rake() {
    let mut env = Env::new();
    let (room, players) = env.start_game(2);

    let r = env.room(&room);
    assert_eq!(r.pot, 2 * STAKE);
    for (seat, p) in r.players.iter().enumerate() {
        assert!(p.hand.len() >= 7, "seat {seat} dealt {}", p.hand.len());
    }
    assert_ne!(r.top_card().kind, WILD_DRAW_FOUR, "starting card is never a Wild Draw Four");

    env.play_out(room, &players);

    let r = env.room(&room);
    assert_eq!(r.status, RoomStatus::Finished);
    let winner = r.winner.unwrap();
    let wseat = r.players.iter().position(|p| p.wallet == winner).unwrap();
    assert!(r.players[wseat].hand.is_empty());

    let treasury_before = env.balance(&pk(&env.treasury.pubkey()));
    let winner_before = env.balance(&winner);
    env.settle(room).unwrap();
    let rake = 2 * STAKE * RAKE_BPS as u64 / 10_000;
    assert_eq!(env.balance(&pk(&env.treasury.pubkey())) - treasury_before, rake);
    let rent_back = if winner == r.creator { env.svm.minimum_balance_for_rent_exemption(8 + Room::INIT_SPACE) } else { 0 };
    assert_eq!(env.balance(&winner) - winner_before, 2 * STAKE - rake + rent_back);
    assert!(!env.exists(&room), "room closed after settle");
}

#[test]
fn four_player_games_finish() {
    for _ in 0..3 {
        let mut env = Env::new();
        let (room, players) = env.start_game(4);
        env.play_out(room, &players);
        assert_eq!(env.room(&room).status, RoomStatus::Finished);
        env.settle(room).unwrap();
    }
}

#[test]
fn rejects_invalid_actions() {
    let mut env = Env::new();
    let (room, players) = env.start_game(2);
    let r = env.room(&room);
    let seat = r.turn as usize;
    let other = 1 - seat;
    let hand = players[seat].hand(&r, seat);
    let (slot, _, d) = hand[0];

    // Not your turn.
    let ohand = players[other].hand(&r, other);
    let e = env.play(&players[other], room, ohand[0].0, ohand[0].2, RED).unwrap_err();
    assert!(e.contains("NotYourTurn"), "{e}");

    // Revealing someone else's seed / a wrong seed fails the Merkle check.
    let data = cardpot::instruction::PlayCard {
        slot,
        seed: players[other].seeds[d as usize],
        proof: seed_proof(&players[seat].levels, d),
        color: RED,
    }
    .data();
    let i = env.game_ix(&players[seat].kp, room, data);
    let e = env.send(&[i], &[&players[seat].kp]).unwrap_err();
    assert!(e.contains("InvalidSeedProof"), "{e}");

    // Can't pass without drawing.
    let e = env.pass(&players[seat], room).unwrap_err();
    assert!(e.contains("CannotPass"), "{e}");

    // An unplayable card is rejected (if the hand holds one).
    let top = r.top_card();
    if let Some((slot, _, d)) = hand.iter().copied().find(|(_, c, _)| !can_play(*c, top, r.active_color)) {
        let e = env.play(&players[seat], room, slot, d, RED).unwrap_err();
        assert!(e.contains("IllegalPlay"), "{e}");
    }

    // A wild needs a real color.
    if let Some((slot, _, d)) = hand.iter().copied().find(|(_, c, _)| c.is_wild()) {
        let e = env.play(&players[seat], room, slot, d, WILD_COLOR).unwrap_err();
        assert!(e.contains("InvalidColor"), "{e}");
    }

    // After drawing, only the drawn card may be played.
    env.draw(&players[seat], room).unwrap();
    let e = env.draw(&players[seat], room).unwrap_err();
    assert!(e.contains("RandomnessPending"), "{e}");
    env.fulfill(room).unwrap();
    let r = env.room(&room);
    let TurnPhase::Drew { draw_index } = r.phase else { panic!("expected Drew phase") };
    let hand = players[seat].hand(&r, seat);
    if let Some((slot, _, d)) = hand.iter().copied().find(|(_, _, d)| *d != draw_index) {
        let e = env.play(&players[seat], room, slot, d, RED).unwrap_err();
        assert!(e.contains("MustPlayDrawnCard"), "{e}");
    }
    env.pass(&players[seat], room).unwrap();
    assert_eq!(env.room(&room).turn as usize, other);
}

#[test]
fn callback_only_from_vrf_identity_and_current_nonce() {
    let mut env = Env::new();
    let players: Vec<Player> = (0..2).map(|_| env.player()).collect();
    let room = env.create_room(&players[0], 7, 2, vec![]);
    env.join(&players[1], room).unwrap();
    let nonce = env.room(&room).pending.unwrap().nonce;

    // Spoofed identity is rejected.
    let fake = Pubkey::new_unique();
    let e = env.callback(room, [9; 32], nonce, fake).unwrap_err();
    assert!(e.contains("WrongAccount"), "{e}");

    // Stale nonce is ignored.
    env.callback(room, [9; 32], nonce + 5, scoped_identity()).unwrap();
    assert!(env.room(&room).pending.is_some());

    env.callback(room, [9; 32], nonce, scoped_identity()).unwrap();
    let r = env.room(&room);
    assert!(r.pending.is_none());
    assert_eq!(r.players[0].hand.len() + r.players[1].hand.len() >= 14, true);
}

#[test]
fn timeouts_eliminate_and_last_player_wins() {
    let mut env = Env::new();
    let (room, _players) = env.start_game(3);
    let e = env.claim_timeout(room).unwrap_err();
    assert!(e.contains("DeadlineNotReached"), "{e}");

    let first = env.room(&room).turn;
    env.warp(31);
    env.claim_timeout(room).unwrap();
    let r = env.room(&room);
    assert!(!r.players[first as usize].alive);
    assert!(r.players[first as usize].hand.is_empty());
    assert_eq!(r.status, RoomStatus::Active);

    let second = r.turn;
    env.warp(31);
    env.claim_timeout(room).unwrap();
    let r = env.room(&room);
    assert_eq!(r.status, RoomStatus::Finished);
    let survivor = (0..3u8).find(|s| *s != first && *s != second).unwrap();
    assert_eq!(r.winner, Some(r.players[survivor as usize].wallet));
    env.settle(room).unwrap();
}

#[test]
fn lobby_join_leave_and_refunds() {
    let mut env = Env::new();
    let p: Vec<Player> = (0..4).map(|_| env.player()).collect();

    // Allowlisted room: outsiders can't join.
    let private = env.create_room(&p[0], 1, 2, vec![p[0].key(), p[1].key()]);
    let e = env.join(&p[2], private).unwrap_err();
    assert!(e.contains("NotAllowed"), "{e}");

    // Public 3-player room: join, leave (refund), deadline refund.
    let room = env.create_room(&p[0], 2, 3, vec![]);
    let e = env.join(&p[0], room).unwrap_err();
    assert!(e.contains("AlreadyJoined"), "{e}");
    let before = env.balance(&p[1].key());
    env.join(&p[1], room).unwrap();
    assert_eq!(env.room(&room).pot, 2 * STAKE);
    let leave = ix(
        cardpot::instruction::LeaveRoom {}.data(),
        cardpot::accounts::LeaveRoom { player: p[1].key(), room, creator: p[0].key() }.to_account_metas(None),
    );
    env.send(&[leave], &[&p[1].kp]).unwrap();
    // Only tx fees lost.
    assert!(before - env.balance(&p[1].key()) < 100_000);
    assert_eq!(env.room(&room).pot, STAKE);

    env.join(&p[2], room).unwrap();
    let e = env.refund(room, &[p[0].key(), p[2].key()]).unwrap_err();
    assert!(e.contains("JoinDeadlineNotPassed"), "{e}");
    env.warp(601);
    let e = env.join(&p[3], room).unwrap_err();
    assert!(e.contains("JoinDeadlinePassed"), "{e}");
    let e = env.refund(room, &[p[2].key(), p[0].key()]).unwrap_err();
    assert!(e.contains("WrongAccount"), "{e}");
    let b2 = env.balance(&p[2].key());
    env.refund(room, &[p[0].key(), p[2].key()]).unwrap();
    assert_eq!(env.balance(&p[2].key()) - b2, STAKE);
    assert!(!env.exists(&room));
}

#[test]
fn stuck_randomness_can_be_retried_then_aborted() {
    let mut env = Env::new();
    let p: Vec<Player> = (0..2).map(|_| env.player()).collect();
    let room = env.create_room(&p[0], 3, 2, vec![]);
    env.join(&p[1], room).unwrap();
    let first_nonce = env.room(&room).pending.unwrap().nonce;

    let e = env.retry(room).unwrap_err();
    assert!(e.contains("TooEarly"), "{e}");
    env.warp(31);
    env.retry(room).unwrap();
    let pending = env.room(&room).pending.unwrap();
    assert_eq!(pending.nonce, first_nonce + 1);
    // Retries are rate-limited.
    let e = env.retry(room).unwrap_err();
    assert!(e.contains("TooEarly"), "{e}");

    // The superseded request's answer is ignored.
    env.callback(room, [1; 32], first_nonce, scoped_identity()).unwrap();
    assert!(env.room(&room).pending.is_some());

    // Oracle never answers: after the abort window the pot is split, no rake.
    let e = env.refund(room, &[p[0].key(), p[1].key()]).unwrap_err();
    assert!(e.contains("TooEarly"), "{e}");
    env.warp(3600);
    let (b0, b1) = (env.balance(&p[0].key()), env.balance(&p[1].key()));
    env.refund(room, &[p[0].key(), p[1].key()]).unwrap();
    assert_eq!(env.balance(&p[0].key()) - b0, STAKE + env.svm.minimum_balance_for_rent_exemption(8 + Room::INIT_SPACE));
    assert_eq!(env.balance(&p[1].key()) - b1, STAKE);
}

#[test]
fn session_keys_play_but_never_withdraw() {
    let mut env = Env::new();
    let mut p: Vec<Player> = (0..3).map(|_| env.player()).collect();
    for pl in p.iter_mut() {
        let s = Keypair::new();
        // Sessions pay their own move fees and VRF requests.
        env.svm.airdrop(&s.pubkey(), SOL).unwrap();
        pl.session = Some(s);
    }
    let room = env.create_room(&p[0], 11, 3, vec![]);

    // A session key can't be another seat's wallet or session, nor the joiner's own wallet.
    let mut clash = env.player();
    clash.session = Some(p[0].kp.insecure_clone());
    let e = env.join(&clash, room).unwrap_err();
    assert!(e.contains("WrongAccount"), "{e}");
    clash.session = Some(p[0].session.as_ref().unwrap().insecure_clone());
    let e = env.join(&clash, room).unwrap_err();
    assert!(e.contains("WrongAccount"), "{e}");
    // Someone's session key can't take a seat as a wallet either.
    let mut sneaky = env.player();
    sneaky.kp = p[0].session.as_ref().unwrap().insecure_clone();
    sneaky.session = None;
    let e = env.join(&sneaky, room).unwrap_err();
    assert!(e.contains("AlreadyJoined"), "{e}");

    env.join(&p[1], room).unwrap();
    // The session can't leave (and so can't pull the stake out); only the wallet can.
    let leave = |who: &Keypair| {
        ix(
            cardpot::instruction::LeaveRoom {}.data(),
            cardpot::accounts::LeaveRoom { player: pk(&who.pubkey()), room, creator: p[0].key() }.to_account_metas(None),
        )
    };
    let s1 = p[1].session.as_ref().unwrap().insecure_clone();
    let e = env.send(&[leave(&s1)], &[&s1]).unwrap_err();
    assert!(e.contains("WalletRequired"), "{e}");

    env.join(&p[2], room).unwrap();
    env.fulfill(room).unwrap();
    let wallets_before: Vec<u64> = p.iter().map(|pl| env.balance(&pl.key())).collect();

    // Every move is signed by a session key; the wallets never sign again.
    env.play_out(room, &p);
    let r = env.room(&room);
    assert_eq!(r.status, RoomStatus::Finished);
    for (pl, before) in p.iter().zip(&wallets_before) {
        assert_eq!(env.balance(&pl.key()), *before, "wallet paid for a move");
    }
    // The pot goes to the winner's wallet, not their session key.
    let winner = r.winner.unwrap();
    let seat = p.iter().position(|pl| pl.key() == winner).expect("winner is a wallet");
    let session_before = env.balance(&p[seat].session_key());
    let wallet_before = env.balance(&winner);
    env.settle(room).unwrap();
    let rake = 3 * STAKE * RAKE_BPS as u64 / 10_000;
    let rent_back = if seat == 0 { env.svm.minimum_balance_for_rent_exemption(8 + Room::INIT_SPACE) } else { 0 };
    assert_eq!(env.balance(&winner) - wallet_before, 3 * STAKE - rake + rent_back);
    assert_eq!(env.balance(&p[seat].session_key()), session_before);
}

#[test]
fn session_key_cannot_act_for_another_seat() {
    let mut env = Env::new();
    let mut p: Vec<Player> = (0..2).map(|_| env.player()).collect();
    let s = Keypair::new();
    env.svm.airdrop(&s.pubkey(), SOL).unwrap();
    p[1].session = Some(s);
    let room = env.create_room(&p[0], 12, 2, vec![]);
    env.join(&p[1], room).unwrap();
    env.fulfill(room).unwrap();
    let r = env.room(&room);
    let on_turn = r.turn as usize;
    let other = 1 - on_turn;
    // The off-turn seat's actor (session or wallet) can't move for the seat on turn.
    let actor = p[other].actor().insecure_clone();
    let i = env.game_ix(&actor, room, cardpot::instruction::DrawCard {}.data());
    let e = env.send(&[i], &[&actor]).unwrap_err();
    assert!(e.contains("NotYourTurn"), "{e}");
    // The wallet behind a session key can still move itself.
    if on_turn == 1 {
        let w = p[1].kp.insecure_clone();
        let i = env.game_ix(&w, room, cardpot::instruction::DrawCard {}.data());
        env.send(&[i], &[&w]).unwrap();
    }
}
