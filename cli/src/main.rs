//! Operator CLI for the deployed noyou program (`cardpot`), devnet by default.
//!
//! ```text
//! cargo run -p cardpot-cli -- status                 # wallets, program, config
//! cargo run -p cardpot-cli -- init-config            # one-time, upgrade authority only
//! cargo run -p cardpot-cli -- smoke [players] [stake] # full game vs the live VRF oracle
//! cargo run -p cardpot-cli -- resume <room>          # continue a smoke game that was interrupted
//! cargo run -p cardpot-cli -- sweep                  # move the test players' SOL back
//! ```
//!
//! Settings come from the environment, or from `.env.devnet` at the repo root:
//! * `DEVNET_RPC`: RPC URL (default: the public devnet endpoint)
//! * `CARDPOT_KEYPAIR`: admin / fee payer (default `~/.config/solana/cardpot-devnet.json`)
//! * `CARDPOT_TREASURY`: treasury keypair (default `~/.config/solana/cardpot-devnet-treasury.json`)
//! * `CARDPOT_RAKE_BPS`, `CARDPOT_MIN_STAKE`: config for `init-config` (default 500 bps and 0.01 SOL)
//!
//! Smoke-test players are kept in `~/.config/solana/cardpot-devnet-players/` so their
//! SOL can always be recovered. Their card seeds are derived from their key and the
//! room address, so an interrupted game can be resumed.

use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    thread::sleep,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anchor_lang::{prelude::Pubkey, AccountDeserialize, InstructionData, Space, ToAccountMetas};
use base64::Engine;
use cardpot::{cards::*, state::*, ConfigArgs};
use ephemeral_rollups_sdk::vrf::consts as vrf_consts;
use serde_json::{json, Value};
use solana_address::Address;
use solana_hash::Hash;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;

const SOL: u64 = 1_000_000_000;
const PUBLIC_DEVNET: &str = "https://api.devnet.solana.com";
/// Compute limit for player actions (VRF request CPI + Merkle proof). Devnet peak
/// was ~27k (Wild Draw Four); `smoke` reports the real usage after each game.
const ACTION_CU: u32 = 100_000;

type R<T> = Result<T, String>;

// ------------------------------------------------------------------ settings

fn env_file() -> BTreeMap<String, String> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../.env.devnet");
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn setting(key: &str, default: impl FnOnce() -> String) -> String {
    std::env::var(key).ok().or_else(|| env_file().remove(key)).unwrap_or_else(default)
}

fn solana_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME")).join(".config/solana")
}

fn read_keypair(path: &PathBuf) -> R<Keypair> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bytes: Vec<u8> = serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    Keypair::try_from(bytes.as_slice()).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_keypair(path: &PathBuf, kp: &Keypair) -> R<()> {
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::write(path, serde_json::to_string(&kp.to_bytes().to_vec()).unwrap()).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ------------------------------------------------------------------ keys

fn a(p: &Pubkey) -> Address {
    Address::new_from_array(p.to_bytes())
}

fn pk(a: &Address) -> Pubkey {
    Pubkey::new_from_array(a.to_bytes())
}

fn parse_pubkey(s: &str) -> R<Pubkey> {
    let b = bs58::decode(s).into_vec().map_err(|e| format!("{s}: {e}"))?;
    Ok(Pubkey::new_from_array(b.try_into().map_err(|_| format!("{s}: not 32 bytes"))?))
}

fn config_pda() -> Pubkey {
    Pubkey::find_program_address(&[cardpot::CONFIG_SEED], &cardpot::ID).0
}

fn room_pda(creator: &Pubkey, id: u64) -> Pubkey {
    Pubkey::find_program_address(&[cardpot::ROOM_SEED, creator.as_ref(), &id.to_le_bytes()], &cardpot::ID).0
}

fn program_data() -> Pubkey {
    let loader = parse_pubkey("BPFLoaderUpgradeab1e11111111111111111111111").unwrap();
    Pubkey::find_program_address(&[cardpot::ID.as_ref()], &loader).0
}

fn queue() -> Pubkey {
    Pubkey::new_from_array(vrf_consts::DEFAULT_QUEUE.to_bytes())
}

fn vrf_program() -> Pubkey {
    Pubkey::new_from_array(vrf_consts::VRF_PROGRAM_ID.to_bytes())
}

fn slot_hashes() -> Pubkey {
    parse_pubkey("SysvarS1otHashes111111111111111111111111111").unwrap()
}

// ------------------------------------------------------------------ RPC

struct Rpc {
    url: String,
    agent: ureq::Agent,
    /// Slot of our latest confirmed transaction; reads wait until the node has it.
    min_slot: u64,
}

impl Rpc {
    fn new(url: String) -> Self {
        Rpc { url, agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build(), min_slot: 0 }
    }

    fn call(&self, method: &str, params: Value) -> R<Value> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut wait = 300;
        for attempt in 0.. {
            let retry = match self.agent.post(&self.url).send_json(body.clone()) {
                Ok(res) => {
                    let v: Value = res.into_json().map_err(|e| format!("{method}: {e}"))?;
                    match v.get("error") {
                        None => return Ok(v["result"].clone()),
                        // Node behind our last write / rate limited: try again shortly.
                        Some(e) if matches!(e["code"].as_i64(), Some(-32016) | Some(-32429)) => format!("{e}"),
                        Some(e) => return Err(rpc_error(e)),
                    }
                }
                Err(ureq::Error::Status(code, _)) if code == 429 || code >= 500 => format!("HTTP {code}"),
                Err(ureq::Error::Transport(t)) => t.kind().to_string(),
                Err(ureq::Error::Status(code, _)) => return Err(format!("{method}: HTTP {code}")),
            };
            if attempt == 8 {
                return Err(format!("{method}: {retry}"));
            }
            sleep(Duration::from_millis(wait));
            wait = (wait * 2).min(4_000);
        }
        unreachable!()
    }

    fn blockhash(&self) -> R<Hash> {
        let v = self.call("getLatestBlockhash", json!([{ "commitment": "confirmed" }]))?;
        let s = v["value"]["blockhash"].as_str().ok_or("no blockhash")?;
        let b: [u8; 32] = bs58::decode(s).into_vec().map_err(|e| e.to_string())?.try_into().map_err(|_| "bad hash")?;
        Ok(Hash::new_from_array(b))
    }

    /// `(lamports, data, owner)`, or None if the account doesn't exist.
    fn account(&self, key: &Pubkey) -> R<Option<(u64, Vec<u8>, String)>> {
        let mut opts = json!({ "encoding": "base64", "commitment": "confirmed" });
        if self.min_slot > 0 {
            opts["minContextSlot"] = json!(self.min_slot);
        }
        let v = self.call("getAccountInfo", json!([key.to_string(), opts]))?;
        let acc = &v["value"];
        if acc.is_null() {
            return Ok(None);
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(acc["data"][0].as_str().unwrap_or_default())
            .map_err(|e| e.to_string())?;
        Ok(Some((acc["lamports"].as_u64().unwrap_or(0), data, acc["owner"].as_str().unwrap_or_default().to_string())))
    }

    fn balance(&self, key: &Pubkey) -> R<u64> {
        Ok(self.account(key)?.map(|(l, ..)| l).unwrap_or(0))
    }

    fn rent(&self, len: usize) -> R<u64> {
        self.call("getMinimumBalanceForRentExemption", json!([len]))?.as_u64().ok_or("bad rent".into())
    }

    /// Signs, sends and waits for `confirmed`. Returns the signature.
    fn send(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> R<String> {
        for _ in 0..3 {
            let tx = Transaction::new_signed_with_payer(ixs, Some(&signers[0].pubkey()), signers, self.blockhash()?);
            let wire = base64::engine::general_purpose::STANDARD.encode(bincode::serialize(&tx).map_err(|e| e.to_string())?);
            let sig = self
                .call(
                    "sendTransaction",
                    json!([wire, { "encoding": "base64", "preflightCommitment": "confirmed", "maxRetries": 5 }]),
                )?
                .as_str()
                .ok_or("no signature")?
                .to_string();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(45) {
                sleep(Duration::from_millis(400));
                let v = self.call("getSignatureStatuses", json!([[sig]]))?;
                let st = &v["value"][0];
                if st.is_null() {
                    continue;
                }
                if !st["err"].is_null() {
                    return Err(format!("{sig} failed: {}", st["err"]));
                }
                if matches!(st["confirmationStatus"].as_str(), Some("confirmed") | Some("finalized")) {
                    self.min_slot = self.min_slot.max(st["slot"].as_u64().unwrap_or(0));
                    return Ok(sig);
                }
            }
            eprintln!("  {sig} not confirmed in 45s, resending");
        }
        Err("transaction never confirmed".into())
    }

    fn room(&self, key: &Pubkey) -> R<Option<Room>> {
        match self.account(key)? {
            None => Ok(None),
            Some((0, ..)) => Ok(None),
            Some((_, data, _)) => Room::try_deserialize(&mut data.as_slice()).map(Some).map_err(|e| e.to_string()),
        }
    }

    fn config(&self) -> R<Option<cardpot::state::Config>> {
        match self.account(&config_pda())? {
            None => Ok(None),
            Some((_, data, _)) => {
                cardpot::state::Config::try_deserialize(&mut data.as_slice()).map(Some).map_err(|e| e.to_string())
            }
        }
    }
}

fn rpc_error(e: &Value) -> String {
    let mut s = e["message"].as_str().unwrap_or("RPC error").to_string();
    if let Some(logs) = e["data"]["logs"].as_array() {
        for l in logs {
            s.push_str("\n    ");
            s.push_str(l.as_str().unwrap_or_default());
        }
    }
    s
}

// ------------------------------------------------------------------ instructions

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

fn cu_limit(units: u32) -> Instruction {
    Instruction {
        program_id: a(&parse_pubkey("ComputeBudget111111111111111111111111111111").unwrap()),
        accounts: vec![],
        data: [vec![2u8], units.to_le_bytes().to_vec()].concat(),
    }
}

fn transfer(from: &Address, to: &Address, lamports: u64) -> Instruction {
    Instruction {
        program_id: Address::new_from_array([0; 32]),
        accounts: vec![AccountMeta::new(*from, true), AccountMeta::new(*to, false)],
        data: [2u32.to_le_bytes().to_vec(), lamports.to_le_bytes().to_vec()].concat(),
    }
}

fn game_ix(signer: &Pubkey, room: Pubkey, data: Vec<u8>) -> Instruction {
    ix(
        data,
        cardpot::accounts::GameAction {
            player: *signer,
            room,
            oracle_queue: queue(),
            program_identity: cardpot::PROGRAM_IDENTITY,
            vrf_program: vrf_program(),
            slot_hashes: slot_hashes(),
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
    )
}

fn simple_ix(signer: &Pubkey, room: Pubkey, data: Vec<u8>) -> Instruction {
    ix(data, cardpot::accounts::SimpleAction { player: *signer, room }.to_account_metas(None))
}

// ------------------------------------------------------------------ players

struct Player {
    kp: Keypair,
    seeds: Vec<[u8; 32]>,
    levels: Vec<Vec<[u8; 32]>>,
}

impl Player {
    /// Seeds are secret to the player: derived from their private key and the room.
    fn new(kp: Keypair, room: &Pubkey) -> Self {
        let secret = kp.to_bytes();
        let seeds: Vec<[u8; 32]> = (0..MAX_DRAWS)
            .map(|i| solana_sha256_hasher::hashv(&[b"cardpot-cli:seed", &secret[..32], room.as_ref(), &i.to_le_bytes()]).to_bytes())
            .collect();
        let levels = build_seed_tree(&seeds);
        Player { kp, seeds, levels }
    }

    fn key(&self) -> Pubkey {
        pk(&self.kp.pubkey())
    }

    fn root(&self) -> [u8; 32] {
        self.levels.last().unwrap()[0]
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

fn players_dir() -> PathBuf {
    solana_dir().join("cardpot-devnet-players")
}

fn player_keypair(i: usize) -> R<Keypair> {
    let path = players_dir().join(format!("p{i}.json"));
    if path.exists() {
        return read_keypair(&path);
    }
    let kp = Keypair::new();
    write_keypair(&path, &kp)?;
    Ok(kp)
}

fn existing_player_keypairs() -> Vec<Keypair> {
    (0..4).filter_map(|i| read_keypair(&players_dir().join(format!("p{i}.json"))).ok()).collect()
}

// ------------------------------------------------------------------ app

struct App {
    rpc: Rpc,
    admin: Keypair,
    treasury: Keypair,
    /// (label, signature) of every transaction we sent, for the compute report.
    sent: Vec<(&'static str, String)>,
}

fn sol(l: u64) -> String {
    format!("{:.6} SOL", l as f64 / SOL as f64)
}

fn signed_sol(l: i128) -> String {
    format!("{}{:.6} SOL", if l < 0 { "-" } else { "+" }, l.unsigned_abs() as f64 / SOL as f64)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn card_name(c: Card) -> String {
    let color = ["red", "yellow", "green", "blue", "wild"][c.color.min(4) as usize];
    let kind = match c.kind {
        0..=9 => c.kind.to_string(),
        SKIP => "skip".into(),
        REVERSE => "reverse".into(),
        DRAW_TWO => "+2".into(),
        WILD => "wild".into(),
        _ => "wild +4".into(),
    };
    if c.is_wild() { kind } else { format!("{color} {kind}") }
}

impl App {
    fn send(&mut self, label: &'static str, ixs: &[Instruction], signers: &[&Keypair]) -> R<String> {
        let sig = self.rpc.send(ixs, signers).map_err(|e| format!("{label}: {e}"))?;
        self.sent.push((label, sig.clone()));
        Ok(sig)
    }

    fn status(&mut self) -> R<()> {
        let admin = pk(&self.admin.pubkey());
        let treasury = pk(&self.treasury.pubkey());
        println!("program   {}", cardpot::ID);
        match self.rpc.account(&cardpot::ID)? {
            Some((_, _, owner)) => {
                println!("          deployed (owner {owner})");
                if let Some((_, d, _)) = self.rpc.account(&program_data())? {
                    let auth = if d.get(12) == Some(&1) { Pubkey::new_from_array(d[13..45].try_into().unwrap()).to_string() } else { "none (immutable)".into() };
                    println!("          {} bytes, upgrade authority {auth}", d.len().saturating_sub(45));
                }
            }
            None => println!("          NOT deployed"),
        }
        println!("admin     {admin}  {}", sol(self.rpc.balance(&admin)?));
        println!("treasury  {treasury}  {}", sol(self.rpc.balance(&treasury)?));
        for (i, kp) in existing_player_keypairs().iter().enumerate() {
            println!("player {i}  {}  {}", kp.pubkey(), sol(self.rpc.balance(&pk(&kp.pubkey()))?));
        }
        match self.rpc.config()? {
            None => println!("config    not initialized"),
            Some(c) => {
                println!("config    {}", config_pda());
                println!("          admin {}  treasury {}", c.admin, c.treasury);
                println!("          oracle queue {}", c.oracle_queue);
                println!(
                    "          rake {} bps, min stake {}, turn {}s, join {}s, vrf retry {}s / abort {}s{}",
                    c.rake_bps,
                    sol(c.min_stake),
                    c.turn_timeout_secs,
                    c.join_timeout_secs,
                    c.vrf_retry_secs,
                    c.vrf_abort_secs,
                    if c.paused { ", PAUSED" } else { "" }
                );
            }
        }
        Ok(())
    }

    /// Rake and minimum stake can be overridden with `CARDPOT_RAKE_BPS` and `CARDPOT_MIN_STAKE` (in SOL).
    fn config_args(&self) -> R<ConfigArgs> {
        let rake_bps: u16 = setting("CARDPOT_RAKE_BPS", || "500".into()).parse().map_err(|_| "CARDPOT_RAKE_BPS must be an integer")?;
        let min_stake: f64 = setting("CARDPOT_MIN_STAKE", || "0.01".into()).parse().map_err(|_| "CARDPOT_MIN_STAKE must be SOL, e.g. 0.05")?;
        Ok(ConfigArgs {
            treasury: pk(&self.treasury.pubkey()),
            oracle_queue: queue(),
            rake_bps,
            min_stake: (min_stake * SOL as f64).round() as u64,
            turn_timeout_secs: 30,
            join_timeout_secs: 600,
            vrf_retry_secs: 30,
            vrf_abort_secs: 3600,
            paused: false,
        })
    }

    fn init_config(&mut self) -> R<()> {
        if self.rpc.config()?.is_some() {
            println!("config already initialized");
            return self.status();
        }
        let admin = pk(&self.admin.pubkey());
        let treasury = pk(&self.treasury.pubkey());
        let mut ixs = vec![];
        // `settle` credits the treasury directly, so it must already be rent-exempt.
        let need = self.rpc.rent(0)?;
        let have = self.rpc.balance(&treasury)?;
        if have < need {
            ixs.push(transfer(&self.admin.pubkey(), &self.treasury.pubkey(), need - have));
        }
        ixs.push(ix(
            cardpot::instruction::InitConfig { args: self.config_args()? }.data(),
            cardpot::accounts::InitConfig {
                admin,
                config: config_pda(),
                program: cardpot::ID,
                program_data: program_data(),
                system_program: anchor_lang::system_program::ID,
            }
            .to_account_metas(None),
        ));
        let admin_kp = self.admin.insecure_clone();
        let sig = self.send("init_config", &ixs, &[&admin_kp])?;
        println!("initialized config: {sig}");
        self.status()
    }

    /// Tops each player up to `target` lamports from the admin wallet.
    fn fund(&mut self, players: &[&Keypair], target: u64) -> R<()> {
        let mut ixs = vec![];
        for p in players {
            let have = self.rpc.balance(&pk(&p.pubkey()))?;
            if have < target {
                ixs.push(transfer(&self.admin.pubkey(), &p.pubkey(), target - have));
            }
        }
        if !ixs.is_empty() {
            let admin_kp = self.admin.insecure_clone();
            self.send("fund players", &ixs, &[&admin_kp])?;
        }
        Ok(())
    }

    fn smoke(&mut self, n: usize, stake: u64) -> R<()> {
        let cfg = self.rpc.config()?.ok_or("config not initialized; run init-config first")?;
        if stake < cfg.min_stake {
            return Err(format!("stake below the minimum of {}", sol(cfg.min_stake)));
        }
        let kps: Vec<Keypair> = (0..n).map(player_keypair).collect::<R<_>>()?;
        let room_id = now_ms();
        let room = room_pda(&pk(&kps[0].pubkey()), room_id);
        let room_rent = self.rpc.rent(8 + Room::INIT_SPACE)?;
        // Stake + room rent (refunded at settle) + headroom for fees and VRF requests.
        let target = stake + room_rent + SOL / 50;
        self.fund(&kps.iter().collect::<Vec<_>>(), target)?;
        let players: Vec<Player> = kps.into_iter().map(|kp| Player::new(kp, &room)).collect();

        let before = self.balances(&players)?;
        println!("room {room}  ({n} players, stake {})", sol(stake));
        let create = ix(
            cardpot::instruction::CreateRoom {
                room_id,
                stake,
                max_players: n as u8,
                allowlist: vec![],
                seed_root: players[0].root(),
                session: Pubkey::default(),
            }
            .data(),
            cardpot::accounts::CreateRoom {
                creator: players[0].key(),
                config: config_pda(),
                room,
                system_program: anchor_lang::system_program::ID,
            }
            .to_account_metas(None),
        );
        let sig = self.send("create_room", &[create], &[&players[0].kp])?;
        println!("  create_room  {sig}");
        for p in &players[1..] {
            let join = ix(
                cardpot::instruction::JoinRoom { seed_root: p.root(), session: Pubkey::default() }.data(),
                cardpot::accounts::JoinRoom {
                    player: p.key(),
                    room,
                    oracle_queue: queue(),
                    program_identity: cardpot::PROGRAM_IDENTITY,
                    vrf_program: vrf_program(),
                    slot_hashes: slot_hashes(),
                    system_program: anchor_lang::system_program::ID,
                }
                .to_account_metas(None),
            );
            let sig = self.send("join_room", &[cu_limit(ACTION_CU), join], &[&p.kp])?;
            println!("  join_room    {sig}");
        }
        self.finish(room, &players, Some(before))
    }

    fn resume(&mut self, room: Pubkey) -> R<()> {
        let r = self.rpc.room(&room)?.ok_or("room not found (already settled or refunded?)")?;
        let mut kps = existing_player_keypairs();
        let mut players = vec![];
        for seat in &r.players {
            let i = kps.iter().position(|k| pk(&k.pubkey()) == seat.wallet).ok_or(format!("no local keypair for {}", seat.wallet))?;
            players.push(Player::new(kps.remove(i), &room));
        }
        self.finish(room, &players, None)
    }

    fn balances(&self, players: &[Player]) -> R<Vec<u64>> {
        let mut v = vec![self.rpc.balance(&pk(&self.admin.pubkey()))?, self.rpc.balance(&pk(&self.treasury.pubkey()))?];
        for p in players {
            v.push(self.rpc.balance(&p.key())?);
        }
        Ok(v)
    }

    /// Plays the game out against the live oracle, settles and reports.
    fn finish(&mut self, room: Pubkey, players: &[Player], before: Option<Vec<u64>>) -> R<()> {
        let started = Instant::now();
        let admin_kp = self.admin.insecure_clone();
        let mut latencies: Vec<(String, f64)> = vec![];
        let mut waiting: Option<(u32, String, Instant)> = None;
        let mut actions = 0usize;

        let r = loop {
            let r = self.rpc.room(&room)?.ok_or("room disappeared")?;
            if let Some(p) = r.pending {
                let kind = match p.kind {
                    PendingKind::Deal => "deal".to_string(),
                    PendingKind::Penalty { seat, count } => format!("seat {seat} draws {count}"),
                    PendingKind::Voluntary { seat } => format!("seat {seat} draws 1"),
                };
                match &waiting {
                    Some((nonce, ..)) if *nonce == p.nonce => {}
                    _ => waiting = Some((p.nonce, kind, Instant::now())),
                }
                let since = waiting.as_ref().unwrap().2.elapsed();
                if since > Duration::from_secs(r.vrf_retry_secs as u64 + 5) {
                    println!("  oracle silent for {:.0}s, retrying randomness", since.as_secs_f64());
                    self.send("retry_randomness", &[cu_limit(ACTION_CU), game_ix(&pk(&admin_kp.pubkey()), room, cardpot::instruction::RetryRandomness {}.data())], &[&admin_kp])?;
                    waiting = None;
                }
                sleep(Duration::from_millis(250));
                continue;
            }
            if let Some((nonce, kind, t)) = waiting.take() {
                let secs = t.elapsed().as_secs_f64();
                println!("  oracle       {kind} (nonce {nonce}) answered in {secs:.1}s");
                latencies.push((kind, secs));
            }
            if r.status == RoomStatus::Finished {
                break r;
            }
            if r.status != RoomStatus::Active {
                return Err(format!("room is {:?}", r.status));
            }
            actions += 1;
            if actions > 1_000 {
                return Err("game did not finish in 1000 actions".into());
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
                    let data = cardpot::instruction::PlayCard { slot, seed: p.seeds[d as usize], proof: seed_proof(&p.levels, d), color }.data();
                    self.send("play_card", &[cu_limit(ACTION_CU), game_ix(&p.key(), room, data)], &[&p.kp])?;
                    println!("  seat {seat}       plays {:<10} ({} left)", card_name(card), hand.len() - 1);
                }
                (_, TurnPhase::Drew { .. }) => {
                    self.send("pass_turn", &[simple_ix(&p.key(), room, cardpot::instruction::PassTurn {}.data())], &[&p.kp])?;
                    println!("  seat {seat}       passes");
                }
                (_, TurnPhase::Normal) => {
                    self.send("draw_card", &[cu_limit(ACTION_CU), game_ix(&p.key(), room, cardpot::instruction::DrawCard {}.data())], &[&p.kp])?;
                    println!("  seat {seat}       draws");
                }
            }
        };

        let winner = r.winner.ok_or("finished without a winner")?;
        let seat = r.players.iter().position(|p| p.wallet == winner).unwrap();
        let winner_before = self.rpc.balance(&winner)?;
        let treasury_before = self.rpc.balance(&pk(&self.treasury.pubkey()))?;
        let settle = ix(
            cardpot::instruction::Settle {}.data(),
            cardpot::accounts::Settle { config: config_pda(), room, winner, treasury: pk(&self.treasury.pubkey()), creator: r.creator }
                .to_account_metas(None),
        );
        let sig = self.send("settle", &[settle], &[&admin_kp])?;
        let rake = (r.pot as u128 * r.rake_bps as u128 / 10_000) as u64;
        let payout = r.pot - rake;
        let got = self.rpc.balance(&winner)? as i128 - winner_before as i128;
        let got_rake = self.rpc.balance(&pk(&self.treasury.pubkey()))? as i128 - treasury_before as i128;
        // The creator also gets the room's rent back when it closes.
        let rent_back = if winner == r.creator { self.rpc.rent(8 + Room::INIT_SPACE)? as i128 } else { 0 };
        let closed = self.rpc.room(&room)?.is_none();

        println!("\nsettled      {sig}");
        println!("  https://explorer.solana.com/tx/{sig}?cluster=devnet");
        println!("winner       seat {seat} {winner}");
        println!("pot          {}  -> payout {} + rake {}", sol(r.pot), sol(payout), sol(rake));
        let ok = got - rent_back == payout as i128 && got_rake == rake as i128 && closed;
        println!(
            "check        winner {} | treasury {} | room closed: {closed}  => {}",
            signed_sol(got - rent_back),
            signed_sol(got_rake),
            if ok { "OK" } else { "MISMATCH" }
        );
        println!("game         {} player actions, {:.0}s wall clock", actions, started.elapsed().as_secs_f64());
        if !latencies.is_empty() {
            let mut s: Vec<f64> = latencies.iter().map(|(_, s)| *s).collect();
            s.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "oracle       {} answers: min {:.1}s, median {:.1}s, max {:.1}s",
                s.len(),
                s[0],
                s[s.len() / 2],
                s[s.len() - 1]
            );
        }
        if let Some(before) = before {
            let after = self.balances(players)?;
            let cost: i128 = before.iter().map(|&b| b as i128).sum::<i128>() - after.iter().map(|&b| b as i128).sum::<i128>();
            println!("cost         {} in network + VRF fees for the whole game (rake excluded)", sol(cost.max(0) as u64));
        }
        self.compute_report(room);
        if !ok {
            return Err("settlement did not match the expected payout".into());
        }
        Ok(())
    }

    /// Best effort: compute units per instruction type, including the oracle's callbacks.
    fn compute_report(&self, room: Pubkey) {
        let mut by_label: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let ours: BTreeMap<&str, &str> = self.sent.iter().map(|(l, s)| (s.as_str(), *l)).collect();
        let Ok(list) = self.rpc.call("getSignaturesForAddress", json!([room.to_string(), { "commitment": "confirmed", "limit": 1000 }])) else {
            return;
        };
        let mut fees: Vec<u64> = vec![];
        for entry in list.as_array().into_iter().flatten() {
            let Some(sig) = entry["signature"].as_str() else { continue };
            let Ok(tx) = self.rpc.call("getTransaction", json!([sig, { "commitment": "confirmed", "maxSupportedTransactionVersion": 0 }])) else {
                continue;
            };
            let Some(cu) = tx["meta"]["computeUnitsConsumed"].as_u64() else { continue };
            let label = match ours.get(sig) {
                Some(l) => l.to_string(),
                None => {
                    fees.push(tx["meta"]["fee"].as_u64().unwrap_or(0));
                    // The oracle delivers some answers more than once; the VRF program
                    // rejects the repeats before they reach us.
                    if tx["meta"]["err"].is_null() { "oracle callback" } else { "oracle duplicate" }.to_string()
                }
            };
            by_label.entry(label).or_default().push(cu);
        }
        println!("compute      (max / avg units per transaction)");
        for (label, v) in by_label {
            let avg = v.iter().sum::<u64>() / v.len() as u64;
            println!("  {label:<17} {:>7} / {avg:>7}  x{}", v.iter().max().unwrap(), v.len());
        }
        if !fees.is_empty() {
            println!("  the oracle paid {} in fees for its {} transactions", sol(fees.iter().sum()), fees.len());
        }
    }

    fn sweep(&mut self) -> R<()> {
        for kp in existing_player_keypairs() {
            let bal = self.rpc.balance(&pk(&kp.pubkey()))?;
            if bal <= 5_000 {
                continue;
            }
            self.rpc.send(&[transfer(&kp.pubkey(), &self.admin.pubkey(), bal - 5_000)], &[&kp])?;
            println!("{}  returned {}", kp.pubkey(), sol(bal - 5_000));
        }
        self.status()
    }
}

fn run() -> R<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rpc_url = setting("DEVNET_RPC", || PUBLIC_DEVNET.into());
    let admin = read_keypair(&PathBuf::from(setting("CARDPOT_KEYPAIR", || solana_dir().join("cardpot-devnet.json").display().to_string())))?;
    let treasury = read_keypair(&PathBuf::from(setting("CARDPOT_TREASURY", || {
        solana_dir().join("cardpot-devnet-treasury.json").display().to_string()
    })))?;
    let mut app = App { rpc: Rpc::new(rpc_url), admin, treasury, sent: vec![] };

    match args.first().map(String::as_str) {
        Some("status") | None => app.status(),
        Some("init-config") => app.init_config(),
        Some("smoke") => {
            let n: usize = args.get(1).map(|s| s.parse().map_err(|_| "players must be 2-4")).transpose()?.unwrap_or(2);
            if !(2..=4).contains(&n) {
                return Err("players must be 2-4".into());
            }
            let stake: f64 = args.get(2).map(|s| s.parse().map_err(|_| "stake must be SOL, e.g. 0.01")).transpose()?.unwrap_or(0.01);
            app.smoke(n, (stake * SOL as f64).round() as u64)
        }
        Some("resume") => app.resume(parse_pubkey(args.get(1).ok_or("usage: resume <room>")?)?),
        Some("sweep") => app.sweep(),
        Some(other) => Err(format!("unknown command {other}; see the top of cli/src/main.rs")),
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
