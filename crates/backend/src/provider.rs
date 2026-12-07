//! Where model calls come from.
//!
//! The run loop, the tools, compaction and the subagents above it are the
//! same whoever streams the tokens: shroom's own client, a client that routes
//! the call to the device that holds the key, a scripted one in a test. An
//! app that is not shroom brings its own and gets the whole harness.

use std::sync::Arc;

use shroom_ai::{Client, Context, EventStream, Model};

pub trait Provider: Send + Sync {
    /// Stream one model call. Errors arrive as stream items.
    fn stream(&self, model: &Model, context: &Context) -> EventStream;
}

impl Provider for Client {
    fn stream(&self, model: &Model, context: &Context) -> EventStream {
        Client::stream(self, model, context)
    }
}

/// A provider shared by every agent of one app.
pub type Shared = Arc<dyn Provider>;

impl<T: Provider + ?Sized> Provider for Arc<T> {
    fn stream(&self, model: &Model, context: &Context) -> EventStream {
        (**self).stream(model, context)
    }
}
