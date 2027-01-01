//! The commands that give and withdraw access.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anvay_api::{AccessCommand, Token, ask_server, run_access_command};
use anvay_core::{Action, InvalidInput, Principal, ScopePath, Timestamp};
use anvay_storage::StoreError;
use anvay_worker::now;
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Args, Subcommand};
use uuid::Uuid;

use crate::{Failure, open_existing};

const ACTIONS: [&str; 8] =
    ["capture", "lookup", "recall", "operate", "assert", "decide", "erase", "promote"];

/// Every command prints one line of JSON. Run them as the user of the server.
#[derive(Args)]
pub struct AccessOptions {
    /// The folder of a store that a server has made. The server may run or be stopped.
    #[arg(long)]
    data_dir: PathBuf,
    #[command(subcommand)]
    command: AccessArgs,
}

#[derive(Args)]
struct Whose {
    /// Such as `user:asha`, `agent:prospector` or `service:crm`.
    #[arg(long, value_parser = Principal::parse)]
    actor: Principal,
    /// Needed only if the store has several.
    #[arg(long)]
    tenant: Option<Uuid>,
}

#[derive(Args)]
struct What {
    /// Exactly this scope, and none below it. Can be given several times.
    #[arg(long = "scope", required = true, value_parser = ScopePath::parse)]
    scopes: Vec<ScopePath>,
    /// Can be given several times, or as a list with commas.
    #[arg(long = "action", required = true, value_delimiter = ',',
        value_parser = PossibleValuesParser::new(ACTIONS).try_map(action))]
    actions: Vec<Action>,
}

#[derive(Args)]
struct Until {
    /// When it ends, such as `2027-01-31T00:00:00Z`. Without it, it ends when it is withdrawn.
    #[arg(long, value_parser = end)]
    until: Option<Timestamp>,
}

#[derive(Args)]
struct Given {
    /// A file with a new token: `anvay_` and 64 random digits from 0 to 9 and a to f. The token is
    /// never shown, and a command line would show it to others.
    #[arg(long)]
    token_file: PathBuf,
}

#[derive(Subcommand)]
enum AccessArgs {
    /// Show who may do what, also what was withdrawn. Shows no token.
    List {
        #[arg(long)]
        tenant: Option<Uuid>,
    },
    /// Make a tenant. Nothing is shared between two of them.
    NewTenant,
    /// Set up a new store in one step: a tenant, what one actor may do, and its token. The same
    /// again changes nothing, so it can be repeated if an answer was lost.
    Bootstrap {
        #[arg(long, value_parser = Principal::parse)]
        actor: Principal,
        #[command(flatten)]
        what: What,
        #[command(flatten)]
        given: Given,
    },
    /// Add a token that can do the same as another one. Both work until you `revoke` the old one.
    Replace {
        /// The name of the old one, as `list` shows it.
        #[arg(long)]
        credential: String,
        #[command(flatten)]
        given: Given,
        /// When it ends. Without it, when the old one does.
        #[arg(long, value_parser = end)]
        until: Option<Timestamp>,
        /// Needed only if the store has several.
        #[arg(long)]
        tenant: Option<Uuid>,
    },
    /// Let an actor do something in some scopes. Replaces a grant for the same.
    Grant {
        #[command(flatten)]
        whose: Whose,
        #[command(flatten)]
        what: What,
        #[command(flatten)]
        until: Until,
    },
    /// Withdraw what was granted.
    Withdraw {
        #[command(flatten)]
        whose: Whose,
        #[command(flatten)]
        what: What,
    },
    /// Make a token for an actor that has a grant. It is shown only now, so store it at once.
    Issue {
        #[command(flatten)]
        whose: Whose,
        #[command(flatten)]
        until: Until,
    },
    /// Withdraw one token, by the name that `issue` and `list` show.
    Revoke {
        /// Not the token itself, but its name. It is the first 16 digits of its SHA-256.
        #[arg(long)]
        credential: String,
        #[arg(long)]
        tenant: Option<Uuid>,
    },
    /// Withdraw all tokens and grants of an actor.
    Remove {
        #[command(flatten)]
        whose: Whose,
    },
}

fn action(name: String) -> Result<Action, serde_json::Error> {
    serde_json::from_value(name.into())
}

fn end(raw: &str) -> Result<Timestamp, InvalidInput> {
    // The usual message is about the time of an event.
    Timestamp::parse_rfc3339(raw)
        .map_err(|_| InvalidInput::new("until", "must be a time such as 2027-01-31T00:00:00Z"))
}

/// No server answered, but one has the store.
pub fn explain(error: Failure) -> Failure {
    match error.downcast_ref() {
        Some(StoreError::Locked) => "a server is just starting or stopping, or has no socket for \
             this, as its log says. Nothing was changed. Try again, or stop it first"
            .into(),
        _ => error,
    }
}

/// Reads no more than a token can have, whatever the file is.
fn token(file: &Path) -> Result<Token, Failure> {
    let failed = |error| format!("cannot read the token in {}: {error}", file.display());
    let mut text = String::new();
    File::open(file)
        .and_then(|file| file.take(Token::BYTES + 2).read_to_string(&mut text))
        .map_err(failed)?;
    let line = text.strip_suffix('\n').unwrap_or(&text).to_owned();
    Ok(Token::try_from(line)?)
}

impl TryFrom<AccessArgs> for AccessCommand {
    type Error = Failure;

    fn try_from(args: AccessArgs) -> Result<Self, Failure> {
        Ok(match args {
            AccessArgs::Bootstrap { actor, what: What { scopes, actions }, given } => {
                Self::Bootstrap { actor, scopes, actions, token: token(&given.token_file)? }
            }
            AccessArgs::Replace { credential, given, until, tenant } => {
                Self::Replace { tenant, credential, until, token: token(&given.token_file)? }
            }
            AccessArgs::List { tenant } => Self::List { tenant },
            AccessArgs::NewTenant => Self::NewTenant,
            AccessArgs::Grant {
                whose: Whose { actor, tenant },
                what: What { scopes, actions },
                until: Until { until },
            } => Self::Grant { tenant, actor, scopes, actions, until },
            AccessArgs::Withdraw {
                whose: Whose { actor, tenant },
                what: What { scopes, actions },
            } => Self::Withdraw { tenant, actor, scopes, actions },
            AccessArgs::Issue { whose: Whose { actor, tenant }, until: Until { until } } => {
                Self::Issue { tenant, actor, until }
            }
            AccessArgs::Revoke { credential, tenant } => Self::Revoke { tenant, credential },
            AccessArgs::Remove { whose: Whose { actor, tenant } } => Self::Remove { tenant, actor },
        })
    }
}

impl AccessOptions {
    pub fn run(self) -> Result<(), Failure> {
        let command = AccessCommand::try_from(self.command)?;
        let done = if let Some(done) = ask_server(&self.data_dir, &command) {
            done?
        } else {
            let store = open_existing(&self.data_dir).map_err(explain)?;
            run_access_command(&store, command, now())?
        };
        writeln!(std::io::stdout(), "{done}").map_err(|error| {
            format!("this was done, but could not be shown ({error}); see it with `list`")
        })?;
        Ok(())
    }
}
