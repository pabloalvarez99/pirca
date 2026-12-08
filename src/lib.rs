//! pirca: a transactional shell for AI agents.
//!
//! See `docs/DESIGN.md` for the shape of the program and the reasons behind it.
#![deny(unsafe_code)]

pub mod error;
pub mod jail;
pub mod policy;
mod sys;
