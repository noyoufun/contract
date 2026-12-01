# noyou: the `cardpot` program

On-chain, pot-based color-matching card game for Solana (official UNO-style rules). The on-chain program is called `cardpot`.
2–4 players each pay the room's stake into the room account; the first player to empty their hand wins the pot minus the house rake.

Matchmaking is meant to run off-chain. The program enforces everything that touches money or the rules.

## Build & test

Requires Anchor CLI 1.0.2 (`avm install 1.0.2`), Solana CLI ≥ 3, Rust per `rust-toolchain.toml`.

```bash
cargo build-sbf --manifest-path programs/cardpot/Cargo.toml --arch v0   # program -> target/deploy/cardpot.so
cargo test -p cardpot                                                    # unit + LiteSVM integration tests
anchor idl build -o target/idl/cardpot.json -t target/types/cardpot.ts   # IDL + TS types
```

`anchor build` currently fails with Solana CLI 4.x platform tools (SBPFv3 default), hence the explicit `--arch v0` build.
The Anchor macro crates are pinned to 1.0.2 in `Cargo.lock` (anchor-lang 1.0.2 otherwise pulls the incompatible 1.2.x macros) — don't `cargo update` blindly.

Integration tests (`programs/cardpot/tests/game.rs`) run the real MagicBlock VRF program and oracle queue dumped from devnet (`tests/fixtures`), and simulate the oracle's callback.

## Devnet

Deployed at `DZSjtU92XuiUXeufVVYmzExPC1JZSaPLVrsYDC7MUUxH` and configured against MagicBlock's devnet VRF oracle queue
(`Cuj97ggrhhidhbu39TijNVqE74xvKJ69gDervRUXAxGh`): 5% rake, 0.01 SOL minimum stake, 30 s turns.
Full 2- and 4-player games have been played against the live oracle; it answers in about 0.4–0.8 s.

Wallets (all outside the repo, in `~/.config/solana/`):

| File | Role |
|---|---|
| `cardpot-devnet.json` | upgrade authority, config admin, pays for operator transactions |
| `cardpot-devnet-treasury.json` | treasury that receives the rake |
| `cardpot-program-keypair.json` | backup of the program ID keypair (`target/deploy/` is gitignored) |
| `cardpot-devnet-players/` | throwaway players for smoke games |

Operator CLI (`cli/`; reads `DEVNET_RPC` from the environment or `.env.devnet`, see `.env.devnet.example`):

```bash
cargo run -p cardpot-cli -- status              # program, wallets, config
cargo run -p cardpot-cli -- smoke 4 0.01        # full game vs the live oracle, settle, check payout, compute report
cargo run -p cardpot-cli -- resume <room>       # finish a smoke game that was interrupted
cargo run -p cardpot-cli -- sweep               # return the test players' SOL to the admin wallet
```

The CLI's `Player` (seed derivation, Merkle proofs, reading a hidden hand) is the reference for clients.

Upgrading the program:

```bash
cargo build-sbf --manifest-path programs/cardpot/Cargo.toml --arch v0
solana program deploy target/deploy/cardpot.so --program-id DZSjtU92XuiUXeufVVYmzExPC1JZSaPLVrsYDC7MUUxH \
  -k ~/.config/solana/cardpot-devnet.json -u "$DEVNET_RPC" --use-rpc
```

If the new build is larger than the deployed one, run `solana program extend` first.
The MagicBlock oracle sometimes delivers an answer more than once; the VRF program rejects the repeats before they reach the program.

## Clients

The web app lives in a separate repository. It talks to the program only through the accounts and instructions
described here, and its hidden-card code is byte-identical to `src/cards.rs`
(the CLI's `Player` in `cli/src/main.rs` is the reference implementation).

## How it works

| Piece | Where |
|---|---|
| Card model, seed Merkle trees, matching rules | `src/cards.rs` |
| Accounts (`Config`, `Room`) and turn/deal logic | `src/state.rs` |
| Instructions, account validation, events | `src/lib.rs` |

**Money**
- `create_room` / `join_room` deposit the stake into the room PDA. Refundable via `leave_room` while the room is open, or `refund_room` after the join deadline.
- The join that fills the room starts the game (stakes locked from then on).
- `settle` (permissionless): rake (`rake_bps`, snapshotted at room creation) → treasury from Config, rest → winner; room closed, rent back to the creator.
- If the VRF oracle stops answering for `vrf_abort_secs`, `refund_room` splits the pot among surviving players with no rake.

**Hidden hands** — each player commits a Merkle root of 512 secret seeds when joining. Every card received is a slot `(draw_index, rand)` where `rand` comes from MagicBlock VRF requested *after* the action. The card is `sha256(seed ‖ rand ‖ index)` mapped onto the 108-card deck, so only the owner can see it. Playing a card reveals its seed + Merkle proof; the program recomputes and validates it. Draws are "with replacement" (no shared shuffled deck), which makes card counting impossible but otherwise plays like the real thing.

Clients should derive the seeds deterministically from a wallet signature (Ed25519 is deterministic) so a player can resume on another device.

**Liveness**
- 30 s turn timer; `claim_timeout` (permissionless) eliminates the stalling player; their stake stays in the pot; last player standing wins.
- `retry_randomness` re-requests VRF after `vrf_retry_secs` (rate-limited).
- Optional per-player session key so moves don't need wallet popups (session keys can never leave or withdraw).

## Rules implemented

Official rules, single round, first to empty their hand takes the pot:
- Match color or number/symbol; Wild / Wild Draw Four always playable (wild requires a chosen color).
- Draw Two / Wild Draw Four: next player draws 2/4 and loses their turn. **No stacking.**
- Skip; Reverse (acts as Skip with 2 players). **No jump-in.**
- Drawing is optional (allowed even with a playable card); the drawn card may be played immediately, otherwise `pass_turn`.
- No "call UNO" rule: going down to one card needs no call and can't be penalized. A catch race would depend on transaction speed, which is unfair on-chain.
- Starting card: Wild Draw Four is redrawn; Skip skips the first player; Reverse lets the dealer (last seat) start counter-clockwise; Draw Two makes the first player draw 2 and skip; Wild lets the first player play anything.

Deliberate deviations (can become lobby settings later):
- **Wild Draw Four challenge is not supported** — proving a hand had no matching color would reveal it publicly. Wild Draw Four is always legal.
- Draws are with replacement (see above).
- Hand size is capped at 48 and draws per player at 512; exceeding either eliminates the player (practically unreachable).

## Not done yet

- An indexer that records settled games from chain (for match history).
- Off-chain matchmaker (creates allowlisted rooms).
- Security audit before real money.

## License

MIT, see [LICENSE](LICENSE).
