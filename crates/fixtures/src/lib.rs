//! Reproducible fixtures for the control-maestro stages.
//!
//! * [`witness`] is the controlled test application that shows a window,
//!   records typed text/clicks in X11 properties and exposes a random identity
//!   token.
//! * [`harness`] starts private sessions plus a witness and offers the small
//!   API used by the stage-0 demo and integration tests.
//! * [`live_game`] is the deterministic synthetic game/frame-source fixture
//!   used to exercise the live-perception profile without a real codec, GPU or
//!   network.

pub mod harness;
pub mod live_game;
pub mod witness;
