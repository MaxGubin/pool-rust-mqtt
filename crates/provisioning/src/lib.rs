//! Hardware-independent parts of the pool controller's setup: the settings and their validation,
//! the format they are stored in, the setup page, and the captive-portal DNS replies.
//!
//! The firmware (`firmware/src/settings.rs`, `firmware/src/setup_portal.rs`) adds flash storage,
//! Wi-Fi and the sockets. Keeping this part separate lets it be tested on the PC.

mod dns;
mod form;
mod page;
mod settings;

pub use dns::dns_reply;
pub use form::{FormError, parse_form};
pub use page::{render_form, render_saved};
pub use settings::{DEFAULT_TIME_ZONE, Settings, posted_values};
