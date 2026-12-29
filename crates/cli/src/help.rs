//! `harness --help` and the help of each command.

use crate::client::style::Paint;

struct Command {
    name: &'static str,
    about: &'static str,
    usage: &'static [&'static str],
    options: &'static [(&'static str, &'static str)],
    notes: &'static [&'static str],
}

/// The options of every command that asks a server.
const SERVER: [(&str, &str); 2] = [
    ("--url URL", "Server to use. Without it: HARNESS_URL, then http://127.0.0.1:8787"),
    ("--no-autostart", "Do not start a server when none is running"),
];
const JSON: (&str, &str) = ("--json", "Print JSON, for scripts");
const APPROVAL: &str = "A permission is answered with /approve once, /approve always or /approve reject.";

const WORK: &[Command] = &[
    Command {
        name: "tui",
        about: "Full-screen interface. harness alone opens it too",
        usage: &["harness [tui] [--session ID | --new [--cwd DIR]]"],
        options: &[
            ("--session ID", "Open this session. Without it: the one used last"),
            ("--new", "Create a session in the current directory"),
            ("--cwd DIR", "Directory for --new"),
        ],
        notes: &["F1 shows the keys."],
    },
    Command {
        name: "chat",
        about: "Chat line by line in a plain terminal",
        usage: &["harness chat [--session ID | --new [--cwd DIR]]"],
        options: &[
            ("--session ID", "Continue this session. Without it: the one used last"),
            ("--new", "Create a session in the current directory"),
            ("--cwd DIR", "Directory for --new"),
        ],
        notes: &["/help lists what you can type. /exit leaves.", APPROVAL],
    },
    Command {
        name: "run",
        about: "Do one task, print the answer and exit",
        usage: &["harness run \"PROMPT\" [--session ID] [--json [--no-stream]]"],
        options: &[
            ("--session ID", "Continue this session. Without it: a new one in the current directory"),
            ("--json", "Print events, one JSON object per line"),
            ("--no-stream", "With --json: only finished events"),
        ],
        notes: &[
            APPROVAL,
            "When the input is closed, the permission is rejected.",
            "Exit codes: 0 success, 1 failure, 2 wrong usage, 3 permission denied, 4 paused until the quota is back,",
            "130 interrupted.",
        ],
    },
];

const LOOK: &[Command] = &[
    Command { name: "sessions", about: "List the sessions", usage: &["harness sessions"], options: &[], notes: &[] },
    Command {
        name: "session",
        about: "Create, change or read one session",
        usage: &["harness session create [OPTIONS]", "harness session set ID [OPTIONS]", "harness session get ID"],
        options: &[
            ("--cwd DIR", "create: project directory. Without it: the current one"),
            ("--title TITLE", "Title"),
            ("--tier TIER", "low, med, high or xhigh"),
            ("--effort EFFORT", "off, low, medium, high, xhigh, max or persistent"),
            ("--policy POLICY", "default asks, auto_edits allows file edits, auto_approve allows everything"),
            ("--no-auto-tier", "Keep tier and effort fixed"),
            ("--features KEY=VALUE", "Change a feature switch of this session. Several: commas, or repeat it"),
            ("--features-json JSON", "The same as a JSON object"),
            JSON,
        ],
        notes: &[],
    },
    Command {
        name: "settings",
        about: "Show the settings of the server",
        usage: &["harness settings [SECTION] [--json]"],
        options: &[JSON],
        notes: &["Sections: features, tiers, decision, providers, mcp, devices, usage, appearance"],
    },
    Command {
        name: "chatgpt",
        about: "Sign in to ChatGPT",
        usage: &["harness chatgpt login [--device]", "harness chatgpt status | import | logout"],
        options: &[("--device", "Show a code to enter on another device")],
        notes: &["import copies the sign-in of the Codex CLI."],
    },
    Command {
        name: "cache-keepalive",
        about: "Show or change the cache keep-alive",
        usage: &["harness cache-keepalive [JSON_PATCH]"],
        options: &[],
        notes: &["Example: harness cache-keepalive '{\"max_idle_keepalives\":0}'"],
    },
];

const SERVE: &[Command] = &[
    Command {
        name: "serve",
        about: "Start the server and open the web interface",
        usage: &["harness serve [OPTIONS]"],
        options: &[
            ("--port PORT", "Port to listen on. Without it: HARNESS_PORT, then 8787"),
            ("--no-open", "Do not open a browser"),
            ("--data-dir DIR", "Database and stored files"),
            ("--auth-dir DIR", "Main key of this computer"),
            ("--config FILE", "Configuration file"),
            ("--web-dist DIR", "Folder of the web build"),
            ("--lan", "Also listen on the private network addresses of this computer"),
            ("--lan-address IP", "Listen on this private IPv4 address. Can be repeated"),
            ("--save-lan", "Store the addresses of this start"),
            ("--host HOST", "Accept this extra host name. Can be repeated"),
            ("--origin ORIGIN", "Accept requests from this extra web origin. Can be repeated"),
            ("--keeper-ipc ENDPOINT", "Connect to a keeper. Set by the deployment scripts"),
        ],
        notes: &[],
    },
    Command {
        name: "backup",
        about: "Check a backup copy",
        usage: &["harness backup verify --snapshot-db FILE --session-id ID"],
        options: &[],
        notes: &["Keep the folder blobs beside the copy. Nothing is restored."],
    },
    Command {
        name: "vacuum",
        about: "Shrink the database",
        usage: &["harness vacuum --data-dir DIR"],
        options: &[],
        notes: &["Stop the server first and keep twice the size of the database free."],
    },
    Command {
        name: "ops",
        about: "List, clean or roll back releases (Windows)",
        usage: &["harness ops list [--keep N]", "harness ops clean [--keep N] [--yes]", "harness ops rollback COMMIT"],
        options: &[],
        notes: &["clean only shows what it would delete until --yes is given."],
    },
    Command {
        name: "deploy",
        about: "Switch to a prepared release",
        usage: &["harness deploy --hot RELEASE --keeper-ipc ENDPOINT"],
        options: &[],
        notes: &[],
    },
    Command {
        name: "keeper",
        about: "The process behind managed deployments",
        usage: &[
            "harness keeper status ENDPOINT [ID]",
            "harness keeper preflight RELEASE DATA_DIR CONFIG",
            "harness keeper run ENDPOINT [--brain RELEASE -- SERVE_OPTIONS]",
        ],
        options: &[],
        notes: &[],
    },
];

const GROUPS: [(&str, &[Command]); 3] =
    [("Work", WORK), ("Sessions and settings", LOOK), ("Server and maintenance", SERVE)];
const COLUMN: usize = 24;

fn rows<'a>(rows: impl IntoIterator<Item = (&'a str, &'a str)>, paint: Paint) -> String {
    rows.into_iter().map(|(name, text)| format!("  {}{text}\n", paint.bold(&format!("{name:<COLUMN$}")))).collect()
}

pub(crate) fn all(paint: Paint) -> String {
    let title = |text: &str| paint.accent(&paint.bold(text));
    let mut out = format!("Harness CLI\n\n{}\n  harness [COMMAND] [OPTIONS]\n", title("Usage"));
    for (group, commands) in GROUPS {
        out += &format!("\n{}\n{}", title(group), rows(commands.iter().map(|c| (c.name, c.about)), paint));
    }
    let more = [("help COMMAND", "The options of one command"), ("--version, -V", "Version")];
    out += &rows(more, paint);
    out += &format!("\n{}\n{}", title("Options of every command that asks a server"), rows(SERVER, paint));
    let environment = [
        ("HARNESS_HOME", "Data and configuration. Without it: ~/.harness"),
        ("HARNESS_PORT", "Port of the local server. Without it: 8787"),
        ("HARNESS_URL", "Server to use"),
        ("NO_COLOR", "Any value turns the colours off"),
    ];
    out += &format!("\n{}\n{}", title("Environment"), rows(environment, paint));
    out += &format!("\n{}\n", title("Examples"));
    for example in [
        "harness run \"Find out why the tests fail\"",
        "harness chat --new --cwd path/to/project",
        "harness settings tiers",
    ] {
        out += &format!("  {example}\n");
    }
    out
}

/// None when there is no such command.
pub(crate) fn command(name: &str, paint: Paint) -> Option<String> {
    let (group, command) =
        GROUPS.iter().flat_map(|(group, all)| all.iter().map(move |c| (*group, c))).find(|(_, c)| c.name == name)?;
    let title = |text: &str| paint.accent(&paint.bold(text));
    let mut out = format!("{}\n\n{}\n", command.about, title("Usage"));
    for usage in command.usage {
        out += &format!("  {usage}\n");
    }
    let server: &[_] = if group == GROUPS[2].0 { &[] } else { &SERVER };
    if !command.options.is_empty() || !server.is_empty() {
        out += &format!("\n{}\n{}", title("Options"), rows(command.options.iter().chain(server).copied(), paint));
    }
    if !command.notes.is_empty() {
        out += &format!("\n{}\n", command.notes.join("\n"));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_help_names_every_command_and_fits_a_terminal() {
        let whole = all(Paint::plain());
        for command_ in GROUPS.iter().flat_map(|(_, commands)| *commands) {
            let own = command(command_.name, Paint::plain()).unwrap();
            assert!(whole.contains(&format!("\n  {} ", command_.name)) && own.contains("harness "), "{own}");
            for line in whole.lines().chain(own.lines()) {
                assert!(line.len() <= 110, "too long: {line}");
            }
        }
        assert_eq!(command("frob", Paint::plain()), None);
    }
}
