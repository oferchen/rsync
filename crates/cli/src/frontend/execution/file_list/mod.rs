//! Loading, parsing and resolving `--files-from` lists and transfer operands.

mod loader;
mod parser;
mod resolver;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use loader::read_file_list_from_reader;
pub(crate) use loader::{FileListError, load_file_list_operands, open_file_list};
pub(crate) use parser::{operand_is_remote, resolve_files_from_source};
pub(crate) use resolver::resolve_file_list_entries;
