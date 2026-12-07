//! The agent harness: what a model turn is made of.
//!
//! Providers and their streams, the run loop, tool dispatch, compaction,
//! subagents and the JavaScript sandbox — behind one crate, with no UI and no
//! app inside it. Shroom is one app over this; a mycelium app that wants its
//! own agent can depend on exactly these three and never on shroom.
//!
//! The aliases keep each crate's own paths, so this is a boundary and not a
//! rename: [`ai`] is the provider layer, [`engine`] the loop and its store,
//! [`js`] the sandbox.
pub use shroom_ai as ai;
pub use shroom_backend as engine;
pub use shroom_js as js;
