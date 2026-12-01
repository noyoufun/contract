use anchor_lang::prelude::*;

#[error_code]
pub enum CardpotError {
    #[msg("Rake is above the allowed maximum")]
    RakeTooHigh,
    #[msg("Invalid timeout configuration")]
    InvalidTimeouts,
    #[msg("Program is paused")]
    Paused,
    #[msg("Stake is below the minimum")]
    StakeTooLow,
    #[msg("Rooms take 2 to 4 players")]
    InvalidPlayerCount,
    #[msg("Allowlist is too long or misses the creator")]
    InvalidAllowlist,
    #[msg("Room is not open for joining")]
    RoomNotOpen,
    #[msg("Room is full")]
    RoomFull,
    #[msg("Join deadline has passed")]
    JoinDeadlinePassed,
    #[msg("Join deadline has not passed yet")]
    JoinDeadlineNotPassed,
    #[msg("Wallet is not on this room's allowlist")]
    NotAllowed,
    #[msg("Already in this room")]
    AlreadyJoined,
    #[msg("Not a player in this room")]
    NotAPlayer,
    #[msg("Only the player's wallet (not a session key) can do this")]
    WalletRequired,
    #[msg("Game is not in progress")]
    GameNotActive,
    #[msg("Waiting for randomness")]
    RandomnessPending,
    #[msg("No randomness request is pending")]
    NoPendingRandomness,
    #[msg("Too early to retry or abort the randomness request")]
    TooEarly,
    #[msg("Not your turn")]
    NotYourTurn,
    #[msg("Player has been eliminated")]
    PlayerEliminated,
    #[msg("No such card slot in hand")]
    InvalidSlot,
    #[msg("Seed does not match the committed seed tree")]
    InvalidSeedProof,
    #[msg("That card can't be played on the current top card")]
    IllegalPlay,
    #[msg("A wild card needs a chosen color (0-3)")]
    InvalidColor,
    #[msg("After drawing, only the drawn card may be played")]
    MustPlayDrawnCard,
    #[msg("Can only pass after drawing a card")]
    CannotPass,
    #[msg("Can only draw at the start of your turn")]
    CannotDraw,
    #[msg("Turn deadline has not passed")]
    DeadlineNotReached,
    #[msg("Game is not finished")]
    GameNotFinished,
    #[msg("Wrong account supplied")]
    WrongAccount,
    #[msg("Arithmetic overflow")]
    Overflow,
}
