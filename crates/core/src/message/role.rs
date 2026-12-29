use std::fmt;
use std::str::FromStr;

use thiserror::Error;

/// Role used in the trailer portion of an rsync message.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Role {
    /// Sender role (`[sender=…]`).
    Sender,
    /// Receiver role (`[receiver=…]`).
    Receiver,
    /// Client receiver before it forks into receiver and generator
    /// (`[Receiver=…]`).
    ///
    /// upstream: rsync.c:1074-1082 `who_am_i()` returns `"Receiver"` while none
    /// of `am_sender`, `am_generator` or `am_receiver` is set, which on a pull
    /// client is everything before main.c:1141 `do_recv()` forks.
    PreForkReceiver,
    /// Generator role (`[generator=…]`).
    Generator,
    /// Server role (`[server=…]`).
    Server,
    /// Client role (`[client=…]`).
    Client,
    /// Daemon role (`[daemon=…]`).
    Daemon,
}

/// How far a transfer process has come, as upstream's `who_am_i()` sees it.
///
/// oc runs the generator and the receiver as threads of one process; the
/// phase names the process upstream would be in at the same point.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ProcessPhase {
    /// `parse_arguments()` has not returned yet.
    ///
    /// upstream: options.c:103 `am_starting_up = 1`.
    /// It is cleared by `am_starting_up = 0` at options.c:3223
    /// (options.c:1867 for a daemon's own command line).
    StartingUp,
    /// Options are parsed and a receiving side is still one process.
    ///
    /// upstream: main.c:135-136 - `am_receiver` and `am_generator` are "only
    /// set to 1 after the receiver/generator fork".
    BeforeFork,
    /// The parent `do_recv()` leaves running after its fork.
    ///
    /// upstream: main.c:1236 `am_generator = 1`.
    ForkedGenerator,
    /// The child `do_recv()` forks to receive the file data.
    ///
    /// upstream: main.c:1156-1157 `am_receiver = 1`.
    ForkedReceiver,
}

impl Role {
    /// The role upstream's `who_am_i()` names for a process on the server
    /// (`am_server`) or the client side that sends (`am_sender`) or receives,
    /// at `phase`.
    ///
    /// The remote-shell server, the daemon and the client pick the tag of a
    /// failure whose reporter depends on the phase through this one mapping,
    /// so all three name the process upstream would. A sender never forks:
    /// its tag is the same in every phase past start-up.
    ///
    /// upstream: rsync.c:1074-1082 who_am_i() - `am_starting_up` answers
    /// `"server"` or `"client"`; past it `am_sender`, `am_generator` and
    /// `am_receiver` are tested in that order and `"Receiver"` is what is left
    /// for the pre-forked receiver.
    #[must_use]
    pub const fn who_am_i(am_server: bool, am_sender: bool, phase: ProcessPhase) -> Self {
        match (phase, am_sender) {
            (ProcessPhase::StartingUp, _) => {
                if am_server {
                    Self::Server
                } else {
                    Self::Client
                }
            }
            (_, true) => Self::Sender,
            (ProcessPhase::BeforeFork, false) => Self::PreForkReceiver,
            (ProcessPhase::ForkedGenerator, false) => Self::Generator,
            (ProcessPhase::ForkedReceiver, false) => Self::Receiver,
        }
    }

    /// All trailer roles in the canonical ordering used by upstream diagnostics.
    ///
    /// The ordering mirrors how rsync labels emit trailer roles when rendering
    /// diagnostics. Higher layers that need to iterate over every possible role
    /// can depend on this constant rather than re-specifying the sequence.
    ///
    /// # Examples
    ///
    /// ```
    /// use core::message::Role;
    ///
    /// let labels: Vec<&str> = Role::ALL
    ///     .into_iter()
    ///     .map(|role| role.as_str())
    ///     .collect();
    ///
    /// assert_eq!(
    ///     labels,
    ///     ["sender", "receiver", "Receiver", "generator", "server", "client", "daemon"]
    /// );
    /// ```
    #[doc(alias = "trailer roles")]
    pub const ALL: [Self; 7] = [
        Self::Sender,
        Self::Receiver,
        Self::PreForkReceiver,
        Self::Generator,
        Self::Server,
        Self::Client,
        Self::Daemon,
    ];

    /// Returns the trailer identifier used when formatting messages.
    ///
    /// The returned string matches the suffix rendered by upstream rsync. Keeping the
    /// mapping here allows higher layers to reuse the canonical spelling when
    /// constructing out-of-band logs or telemetry derived from
    /// `Message` instances.
    ///
    /// # Examples
    ///
    /// ```
    /// use core::message::Role;
    ///
    /// assert_eq!(Role::Sender.as_str(), "sender");
    /// assert_eq!(Role::Receiver.as_str(), "receiver");
    /// assert_eq!(Role::PreForkReceiver.as_str(), "Receiver");
    /// assert_eq!(Role::Daemon.as_str(), "daemon");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sender => "sender",
            Self::Receiver => "receiver",
            Self::PreForkReceiver => "Receiver",
            Self::Generator => "generator",
            Self::Server => "server",
            Self::Client => "client",
            Self::Daemon => "daemon",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing a [`Role`] from a string fails.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
#[error("unrecognised rsync message role")]
pub struct ParseRoleError {
    _private: (),
}

impl FromStr for Role {
    type Err = ParseRoleError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "sender" => Ok(Self::Sender),
            "receiver" => Ok(Self::Receiver),
            "Receiver" => Ok(Self::PreForkReceiver),
            "generator" => Ok(Self::Generator),
            "server" => Ok(Self::Server),
            "client" => Ok(Self::Client),
            "daemon" => Ok(Self::Daemon),
            _ => Err(ParseRoleError { _private: () }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_contains_seven_roles() {
        assert_eq!(Role::ALL.len(), 7);
    }

    #[test]
    fn all_starts_with_sender() {
        assert_eq!(Role::ALL[0], Role::Sender);
    }

    #[test]
    fn all_ends_with_daemon() {
        assert_eq!(Role::ALL[6], Role::Daemon);
    }

    #[test]
    fn sender_as_str() {
        assert_eq!(Role::Sender.as_str(), "sender");
    }

    #[test]
    fn receiver_as_str() {
        assert_eq!(Role::Receiver.as_str(), "receiver");
    }

    #[test]
    fn pre_fork_receiver_renders_capitalised_like_upstream() {
        assert_eq!(Role::PreForkReceiver.as_str(), "Receiver");
        assert_eq!("Receiver".parse::<Role>().unwrap(), Role::PreForkReceiver);
    }

    #[test]
    fn generator_as_str() {
        assert_eq!(Role::Generator.as_str(), "generator");
    }

    #[test]
    fn server_as_str() {
        assert_eq!(Role::Server.as_str(), "server");
    }

    #[test]
    fn client_as_str() {
        assert_eq!(Role::Client.as_str(), "client");
    }

    #[test]
    fn daemon_as_str() {
        assert_eq!(Role::Daemon.as_str(), "daemon");
    }

    #[test]
    fn display_matches_as_str() {
        for role in Role::ALL {
            assert_eq!(format!("{role}"), role.as_str());
        }
    }

    #[test]
    fn parse_sender() {
        assert_eq!("sender".parse::<Role>().unwrap(), Role::Sender);
    }

    #[test]
    fn parse_receiver() {
        assert_eq!("receiver".parse::<Role>().unwrap(), Role::Receiver);
    }

    #[test]
    fn parse_generator() {
        assert_eq!("generator".parse::<Role>().unwrap(), Role::Generator);
    }

    #[test]
    fn parse_server() {
        assert_eq!("server".parse::<Role>().unwrap(), Role::Server);
    }

    #[test]
    fn parse_client() {
        assert_eq!("client".parse::<Role>().unwrap(), Role::Client);
    }

    #[test]
    fn parse_daemon() {
        assert_eq!("daemon".parse::<Role>().unwrap(), Role::Daemon);
    }

    #[test]
    fn parse_unknown_fails() {
        assert!("unknown".parse::<Role>().is_err());
    }

    #[test]
    fn parse_empty_fails() {
        assert!("".parse::<Role>().is_err());
    }

    #[test]
    fn parse_uppercase_fails() {
        assert!("SENDER".parse::<Role>().is_err());
    }

    #[test]
    fn role_is_clone() {
        let role = Role::Sender;
        let cloned = role;
        assert_eq!(role, cloned);
    }

    #[test]
    fn role_is_copy() {
        let role = Role::Sender;
        let copied = role;
        assert_eq!(role, copied);
    }

    #[test]
    fn role_debug_contains_variant_name() {
        let debug = format!("{:?}", Role::Sender);
        assert!(debug.contains("Sender"));
    }

    #[test]
    fn roles_are_hashable() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(Role::Sender);
        set.insert(Role::Receiver);
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn parse_role_error_display() {
        let err = "invalid".parse::<Role>().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("unrecognised"));
    }

    /// WHY: the tag is upstream's `who_am_i()` (rsync.c:1074-1082), row for row.
    /// `am_starting_up` wins over everything and only then does `am_server`
    /// matter; past it a sender is `sender` whatever the phase, and a
    /// receiving side is the capitalised `Receiver` until `do_recv()` forks
    /// (main.c:1141), then `generator` in the parent (main.c:1236) and
    /// `receiver` in the child (main.c:1157). A receiving server that fails
    /// before the fork is therefore never `generator`.
    #[test]
    fn who_am_i_follows_upstream_row_for_row() {
        use ProcessPhase::{BeforeFork, ForkedGenerator, ForkedReceiver, StartingUp};
        // (am_server, am_sender, phase, who_am_i())
        let table = [
            (false, false, StartingUp, "client"),
            (false, true, StartingUp, "client"),
            (true, false, StartingUp, "server"),
            (true, true, StartingUp, "server"),
            (false, true, BeforeFork, "sender"),
            (true, true, BeforeFork, "sender"),
            (false, true, ForkedGenerator, "sender"),
            (true, true, ForkedReceiver, "sender"),
            (false, false, BeforeFork, "Receiver"),
            (true, false, BeforeFork, "Receiver"),
            (false, false, ForkedGenerator, "generator"),
            (true, false, ForkedGenerator, "generator"),
            (false, false, ForkedReceiver, "receiver"),
            (true, false, ForkedReceiver, "receiver"),
        ];
        for (am_server, am_sender, phase, expected) in table {
            assert_eq!(
                Role::who_am_i(am_server, am_sender, phase).as_str(),
                expected,
                "am_server={am_server} am_sender={am_sender} {phase:?}"
            );
        }
    }

    #[test]
    fn parse_role_error_is_clone() {
        let err = "invalid".parse::<Role>().unwrap_err();
        let cloned = err.clone();
        assert_eq!(err, cloned);
    }
}
