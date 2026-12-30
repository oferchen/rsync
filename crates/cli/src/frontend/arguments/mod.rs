//! CLI argument parsing for the rsync frontend.
//!
//! Hosts the [`ParsedArgs`] structure produced by [`parse_args`] together with
//! supporting helpers for environment defaults, short-option cluster expansion,
//! tri-state flag resolution, program-name detection, bandwidth arguments, and
//! `--stop-*` deadline parsing.

mod bandwidth;
mod env;
mod parsed_args;
mod parser;
mod popt_error;
mod program_name;
mod short_options;
mod stop;

#[cfg(test)]
mod tests;

pub(crate) use bandwidth::BandwidthArgument;
pub(crate) use core::popt_number::parse_popt_int;
pub(crate) use env::{env_iconv_default, env_max_alloc_default, resolve_arg_protection};
pub use parsed_args::ParsedArgs;
pub(crate) use parser::ChecksumThreadsSetting;
pub use parser::parse_args;
pub(crate) use parser::{backup_dir_dot_prefix_len, empty_backup_suffix_error};
pub(crate) use program_name::{ProgramName, detect_program_name};
pub(crate) use stop::{StopOption, StopRequest};
