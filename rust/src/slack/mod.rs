//! Slack plumbing: Web API client, `/iz` dispatch, Socket Mode envelopes, the reconnect loop and the wss transport.
pub mod api;
pub mod commands;
pub mod iz;
pub mod socket;
pub mod ws;
