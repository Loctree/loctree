//! Independent acceptance tests for 0.17.9.
//!
//! Every test drives the real `loct` program on synthetic checkouts with a
//! temporary home directory and a cache of its own. `LOCT_ACCEPTANCE_BIN`
//! points the same contract at another build, for example a released one.
//!
//! Unix only: the fixtures need symbolic links. Git 2.42 or newer is needed
//! for the SHA-256 repository.
#![cfg(unix)]

mod cleaning;
mod comments;
mod freshness;
mod git_shapes;
mod home;
mod leases;
mod links;
mod own_cache;
mod project_files;
mod settings;
mod support;
mod upgrade;
