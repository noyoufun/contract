//! Card model, hidden-card cryptography and play legality.
//!
//! Hidden hands work like this:
//! * On join, every player commits `seed_root`: the Merkle root of `MAX_DRAWS`
//!   secret 32-byte seeds (leaf `i` binds seed `i` to draw index `i`).
//! * Every time a player receives a card, the program stores a slot
//!   `(draw_index, rand)` where `rand` comes from VRF randomness that did not
//!   exist when the seeds were committed.
//! * The card in that slot is `card_for(seed[draw_index], rand, draw_index)`.
//!   Only the owner knows the seed, so only the owner can see the card.
//! * To play it, the owner reveals the seed plus a Merkle proof and the
//!   program recomputes the card.
//!
//! Draws are "with replacement" from the official 108-card distribution,
//! so no shared shuffled deck is needed.

use solana_sha256_hasher::hashv;

pub const RED: u8 = 0;
pub const YELLOW: u8 = 1;
pub const GREEN: u8 = 2;
pub const BLUE: u8 = 3;
/// Color of wild cards; as `active_color` it means "any color may be played".
pub const WILD_COLOR: u8 = 4;

// Kinds 0..=9 are number cards.
pub const SKIP: u8 = 10;
pub const REVERSE: u8 = 11;
pub const DRAW_TWO: u8 = 12;
pub const WILD: u8 = 13;
pub const WILD_DRAW_FOUR: u8 = 14;

pub const DECK_SIZE: u64 = 108;

/// Depth of each player's seed Merkle tree.
pub const SEED_TREE_DEPTH: usize = 9;
/// Maximum number of cards a single player can receive in one game.
pub const MAX_DRAWS: u16 = 1 << SEED_TREE_DEPTH;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Card {
    pub color: u8,
    pub kind: u8,
}

impl Card {
    /// Maps an index into the official 108-card deck to a card.
    /// Per color (25): one 0, two each of 1-9, two Skip, two Reverse, two Draw Two.
    /// Plus 4 Wild and 4 Wild Draw Four.
    pub fn from_deck_index(i: u8) -> Card {
        debug_assert!((i as u64) < DECK_SIZE);
        if i >= 104 {
            return Card { color: WILD_COLOR, kind: WILD_DRAW_FOUR };
        }
        if i >= 100 {
            return Card { color: WILD_COLOR, kind: WILD };
        }
        let color = i / 25;
        let r = i % 25;
        let kind = match r {
            0 => 0,
            1..=18 => (r + 1) / 2,
            19 | 20 => SKIP,
            21 | 22 => REVERSE,
            _ => DRAW_TWO,
        };
        Card { color, kind }
    }

    pub fn encode(self) -> u8 {
        (self.color << 4) | self.kind
    }

    pub fn decode(b: u8) -> Card {
        Card { color: b >> 4, kind: b & 0x0f }
    }

    pub fn is_wild(self) -> bool {
        self.kind == WILD || self.kind == WILD_DRAW_FOUR
    }
}

/// Official matching rule: same color, same number/symbol, or any wild.
/// `active_color == WILD_COLOR` (only possible when the first top card is a Wild)
/// means the first player may play anything.
pub fn can_play(card: Card, top: Card, active_color: u8) -> bool {
    card.is_wild()
        || active_color == WILD_COLOR
        || card.color == active_color
        || (!top.is_wild() && card.kind == top.kind)
}

fn to_index(h: &[u8; 32]) -> u8 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&h[..8]);
    (u64::from_le_bytes(b) % DECK_SIZE) as u8
}

pub fn leaf_hash(draw_index: u16, seed: &[u8; 32]) -> [u8; 32] {
    hashv(&[b"cardpot:leaf".as_slice(), &draw_index.to_le_bytes(), seed]).to_bytes()
}

pub fn node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    hashv(&[b"cardpot:node".as_slice(), left, right]).to_bytes()
}

/// Verifies that `seed` is leaf `draw_index` of the tree committed as `root`.
pub fn verify_seed(root: &[u8; 32], draw_index: u16, seed: &[u8; 32], proof: &[[u8; 32]]) -> bool {
    if proof.len() != SEED_TREE_DEPTH || draw_index >= MAX_DRAWS {
        return false;
    }
    let mut node = leaf_hash(draw_index, seed);
    let mut idx = draw_index;
    for sibling in proof {
        node = if idx & 1 == 0 { node_hash(&node, sibling) } else { node_hash(sibling, &node) };
        idx >>= 1;
    }
    &node == root
}

/// Per-card randomness stored in a hand slot, derived from one VRF output.
pub fn slot_rand(vrf: &[u8; 32], seat: u8, draw_index: u16) -> [u8; 16] {
    let h = hashv(&[b"cardpot:slot".as_slice(), vrf, &[seat], &draw_index.to_le_bytes()]).to_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&h[..16]);
    out
}

/// The private card held in a slot. Computable only with the owner's seed.
pub fn card_for(seed: &[u8; 32], rand: &[u8; 16], draw_index: u16) -> Card {
    let h = hashv(&[b"cardpot:card".as_slice(), seed, rand, &draw_index.to_le_bytes()]).to_bytes();
    Card::from_deck_index(to_index(&h))
}

/// The public starting card. Official rule: a Wild Draw Four is returned and redrawn.
pub fn starting_card(vrf: &[u8; 32]) -> Card {
    let mut k: u32 = 0;
    loop {
        let h = hashv(&[b"cardpot:top".as_slice(), vrf, &k.to_le_bytes()]).to_bytes();
        let c = Card::from_deck_index(to_index(&h));
        if c.kind != WILD_DRAW_FOUR {
            return c;
        }
        k += 1;
    }
}

/// Off-chain helper (clients and tests): builds the full seed tree.
/// Returns all levels, `levels[0]` = leaves, last level = `[root]`.
pub fn build_seed_tree(seeds: &[[u8; 32]]) -> Vec<Vec<[u8; 32]>> {
    assert_eq!(seeds.len(), MAX_DRAWS as usize);
    let mut levels = vec![seeds
        .iter()
        .enumerate()
        .map(|(i, s)| leaf_hash(i as u16, s))
        .collect::<Vec<_>>()];
    while levels.last().unwrap().len() > 1 {
        let prev = levels.last().unwrap();
        let next = prev.chunks(2).map(|p| node_hash(&p[0], &p[1])).collect();
        levels.push(next);
    }
    levels
}

/// Off-chain helper: Merkle proof for leaf `index`.
pub fn seed_proof(levels: &[Vec<[u8; 32]>], index: u16) -> Vec<[u8; 32]> {
    let mut idx = index as usize;
    let mut proof = Vec::with_capacity(SEED_TREE_DEPTH);
    for level in &levels[..levels.len() - 1] {
        proof.push(level[idx ^ 1]);
        idx >>= 1;
    }
    proof
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deck_distribution_matches_official() {
        let mut counts = std::collections::HashMap::new();
        for i in 0..DECK_SIZE as u8 {
            *counts.entry(Card::from_deck_index(i)).or_insert(0) += 1;
        }
        for color in 0..4 {
            assert_eq!(counts[&Card { color, kind: 0 }], 1);
            for kind in 1..=9 {
                assert_eq!(counts[&Card { color, kind }], 2);
            }
            for kind in [SKIP, REVERSE, DRAW_TWO] {
                assert_eq!(counts[&Card { color, kind }], 2);
            }
        }
        assert_eq!(counts[&Card { color: WILD_COLOR, kind: WILD }], 4);
        assert_eq!(counts[&Card { color: WILD_COLOR, kind: WILD_DRAW_FOUR }], 4);
    }

    #[test]
    fn merkle_roundtrip() {
        let seeds: Vec<[u8; 32]> = (0..MAX_DRAWS).map(|i| [(i % 251) as u8; 32]).collect();
        let levels = build_seed_tree(&seeds);
        let root = levels.last().unwrap()[0];
        for i in [0u16, 1, 7, 255, 511] {
            let proof = seed_proof(&levels, i);
            assert!(verify_seed(&root, i, &seeds[i as usize], &proof));
            assert!(!verify_seed(&root, i ^ 1, &seeds[i as usize], &proof));
        }
    }

    #[test]
    fn matching_rules() {
        let top = Card { color: RED, kind: 5 };
        assert!(can_play(Card { color: RED, kind: 9 }, top, RED));
        assert!(can_play(Card { color: BLUE, kind: 5 }, top, RED));
        assert!(!can_play(Card { color: BLUE, kind: 4 }, top, RED));
        assert!(can_play(Card { color: WILD_COLOR, kind: WILD }, top, RED));
        let wild_top = Card { color: WILD_COLOR, kind: WILD };
        assert!(can_play(Card { color: GREEN, kind: 3 }, wild_top, GREEN));
        assert!(!can_play(Card { color: BLUE, kind: 3 }, wild_top, GREEN));
        assert!(can_play(Card { color: BLUE, kind: 3 }, wild_top, WILD_COLOR));
    }
}
