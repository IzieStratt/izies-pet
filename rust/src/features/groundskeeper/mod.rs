//! The bot-management feature: health and resource policy.
//!
//! Registration stays in the feature registry to preserve startup order and existing module IDs.
//! Health settings, state files, and Slack action IDs remain compatible with current installs.

pub mod governor;
pub mod health_monitor;
