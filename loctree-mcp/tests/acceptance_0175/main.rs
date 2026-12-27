//! Independent acceptance tests for the 0.17.5 server.
//!
//! Every test drives the real binary over stdio on a synthetic checkout.

mod cold_clients;
mod exact_name;
mod full_fields;
mod hidden_files;
mod nested_tsconfig;
mod private_files;
mod read_only;
mod root_and_index;
mod short_answer;
mod support;
