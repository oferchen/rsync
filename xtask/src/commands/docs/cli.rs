use crate::cli::DocsArgs;

/// Options accepted by the `docs` command.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DocsOptions {
    /// Whether to open the generated documentation in a browser.
    pub open: bool,
    /// Whether to validate documentation snippets against workspace branding metadata.
    pub validate: bool,
    /// Whether to run only the static document checks, without building docs or doctests.
    pub static_only: bool,
}

impl From<DocsArgs> for DocsOptions {
    fn from(args: DocsArgs) -> Self {
        Self {
            open: args.open,
            validate: args.validate,
            static_only: args.static_only,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_args_default_options() {
        let args = DocsArgs {
            open: false,
            validate: false,
            static_only: false,
        };
        let options: DocsOptions = args.into();
        assert!(!options.open);
        assert!(!options.validate);
    }

    #[test]
    fn from_args_with_open_flag() {
        let args = DocsArgs {
            open: true,
            validate: false,
            static_only: false,
        };
        let options: DocsOptions = args.into();
        assert!(options.open);
        assert!(!options.validate);
    }

    #[test]
    fn from_args_with_validate_flag() {
        let args = DocsArgs {
            open: false,
            validate: true,
            static_only: false,
        };
        let options: DocsOptions = args.into();
        assert!(!options.open);
        assert!(options.validate);
    }

    #[test]
    fn from_args_with_static_only_flag() {
        let args = DocsArgs {
            open: false,
            validate: false,
            static_only: true,
        };
        let options: DocsOptions = args.into();
        assert!(options.static_only);
    }
}
