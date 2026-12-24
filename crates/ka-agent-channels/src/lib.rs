//! Channel adapters. M2: Telegram (Bot API long polling in, throttled
//! messages + approval keyboards out). M4: the MCP bridge.

pub(crate) mod attachments;
pub mod calendar;
pub mod channel;
pub mod commands;
pub mod discord;
pub(crate) mod errfmt;
pub mod fake;
pub mod fake_discord;
pub mod fake_slack;
pub mod grants;
pub mod kbsync;
pub mod matrix;
pub mod multi;
pub mod ops;
pub mod pairing;
pub mod ratelimit;
pub mod refs;
pub mod slack;
pub mod telegram;
pub mod tools;
pub mod voice;
pub mod whatsapp;

pub use channel::Channel;
pub use commands::{commands_for, cron_add, cron_list_text, fmt_interval, help_for, help_text};
pub use matrix::{MatrixChannel, MatrixConfig, MatrixSurface};
pub use multi::MultiSurface;
pub use telegram::{TelegramChannel, TelegramConfig, TelegramSurface};
pub use whatsapp::{WhatsappChannel, WhatsappConfig, WhatsappSurface};
