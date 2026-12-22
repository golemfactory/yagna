//! The ExeUnit link: a direct iroh connection between the requestor's yagna
//! and an ExeUnit, for the requestor's calls of that activity. Control
//! (agreements, activity, usage, payments) stays on yagna's GSB.
//!
//! * Both sides run plain iroh endpoints ([`endpoint`]); their addresses
//!   travel as iroh endpoint tickets, through the provider's yagna.
//! * The provider's yagna vouches for the ExeUnit's endpoint with a
//!   [`voucher`] signed by the agreement's provider identity; the
//!   requestor's yagna checks it before it dials.
//! * The ExeUnit takes connections only from the requestor endpoint the
//!   provider's yagna told it of, and serves the requestor's calls for the
//!   activity there ([`exeunit`]).
//! * The side behind a NAT opens it toward the other before the other
//!   dials, so that a direct path can form ([`nat`]).

pub mod endpoint;
pub mod exeunit;
pub mod gsb;
pub mod nat;
pub mod voucher;

pub use iroh;
pub use iroh_tickets;

/// QUIC application error codes of the link: stream resets and connection
/// closes.
pub mod codes {
    use iroh::endpoint::VarInt;

    /// The peer broke the protocol.
    pub const PROTOCOL: VarInt = VarInt::from_u32(6);
    /// Nothing came in time.
    pub const TIMED_OUT: VarInt = VarInt::from_u32(10);
    /// The opener gave up on the stream.
    pub const CANCELLED: VarInt = VarInt::from_u32(11);
    /// Not served here (the stream), or not from the admitted requestor
    /// endpoint (the connection).
    pub const NOT_ADMITTED: VarInt = VarInt::from_u32(0x100);
    /// No room now: too many requests, or too many connections.
    pub const BUSY: VarInt = VarInt::from_u32(0x101);
    /// The endpoint is closing.
    pub const CLOSING: VarInt = VarInt::from_u32(0x102);
}
