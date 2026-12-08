//! pirca: a transactional shell for AI agents.
//!
//! See `docs/DESIGN.md` for the shape of the program and the reasons behind it.
#![deny(unsafe_code)]

mod cli;
mod crash;
mod edit;
mod error;
mod hash;
mod jail;
mod json;
mod mcp;
mod ops;
mod policy;
mod selftest;
mod shell;
mod show;
mod store;
mod sys;
#[cfg(test)]
mod testing;
mod textdiff;

fn main() {
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect();
    let status = match args {
        Ok(args) => cli::main(&args),
        Err(_) => {
            eprintln!("pirca: arguments must be valid UTF-8");
            2
        }
    };
    std::process::exit(status);
}
