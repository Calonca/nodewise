//! nodewise's record of each change, and `nodewise web`: a read-only web viewer, served on the loopback
//! address, of every project with nodewise active and of the changes agents make in them, live.
//!
//! nodewise writes the records ([`record`]) and serves the viewer ([`server::serve`]), handing it a
//! [`server::Source`] that reads a project's model through nodewise's own functions.

pub mod diff;
pub mod naming;
pub mod record;
pub mod server;
