#[cfg(not(target_os = "linux"))]
compile_error!("momose-ai requires Linux.");

mod config;
mod provider;
mod session;
mod shell_integration;
mod sudo;
mod terminal;
mod tools;

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;

use bpaf::{Args, OptionParser, Parser, construct, long, positional, pure, short};
use config::LocalOptions;
use provider::{Auth, Mode, Provider};

const USAGE: &str = "Usage: ai [--provider PROVIDER] (-p PROMPT | -g GOAL)
       ai [--provider local] [--base-url URL] [--model MODEL] -p PROMPT
       ai auth (login | logout) PROVIDER
       ai default [PROVIDER]
       ai sudo (set | enable | disable | status | clear)
       ai shell-init
       ai hello [NAME]
       ai help [COMMAND]
       ai --help | --version";

enum Command {
    Hello { name: String },
    Help { command: Option<String> },
    Auth(Auth, Provider),
    Default(Option<Provider>),
    Sudo(sudo::Action),
    ShellInit,
    Run(Option<Provider>, Mode, LocalOptions),
}

fn cli() -> OptionParser<Command> {
    let name = positional::<String>("NAME")
        .help("Name to greet")
        .fallback(String::from("world"))
        .display_fallback();
    let hello = construct!(Command::Hello { name })
        .to_options()
        .descr("Print a greeting")
        .command("hello");

    let command = positional::<String>("COMMAND")
        .guard(
            |command| {
                matches!(
                    command.as_str(),
                    "hello" | "help" | "auth" | "default" | "sudo" | "shell-init"
                )
            },
            "Expected 'hello', 'help', 'auth', 'default', 'sudo' or 'shell-init'",
        )
        .optional();
    let help = construct!(Command::Help { command })
        .to_options()
        .descr("Print help for the CLI or a command")
        .command("help");

    let account = || {
        positional::<Provider>("PROVIDER")
            .help("Provider (gpt, claude, gemini, grok)")
            .guard(
                |provider| *provider != Provider::Local,
                "Local sessions do not use ai auth",
            )
    };
    let login = account()
        .map(|provider| Command::Auth(Auth::Login, provider))
        .to_options()
        .descr("Sign in through the provider CLI")
        .command("login");
    let logout = account()
        .map(|provider| Command::Auth(Auth::Logout, provider))
        .to_options()
        .descr("Sign out through the provider CLI")
        .command("logout");
    let auth = construct!([login, logout])
        .to_options()
        .descr("Manage provider subscriptions")
        .command("auth");
    let default = positional::<Provider>("PROVIDER")
        .help("Provider (gpt, claude, gemini, grok, local)")
        .optional()
        .map(Command::Default)
        .to_options()
        .descr("Show or change the default provider")
        .command("default");
    let sudo = sudo::parser().map(Command::Sudo);
    let shell_init = pure(())
        .map(|()| Command::ShellInit)
        .to_options()
        .descr("Print Bash integration for the calling shell")
        .command("shell-init");

    let provider = long("provider")
        .help("Provider (gpt, claude, gemini, grok, local)")
        .argument::<Provider>("PROVIDER")
        .optional();
    let base_url = long("base-url")
        .help("OpenAI-compatible API base URL for the local provider")
        .argument::<String>("URL")
        .optional();
    let model = long("model")
        .help("Model name for the local provider")
        .argument::<String>("MODEL")
        .optional();
    let local = construct!(LocalOptions { base_url, model });
    let prompt = short('p')
        .long("prompt")
        .help("Start an interactive prompt")
        .argument::<String>("PROMPT")
        .guard(
            |text| !text.trim().is_empty(),
            "The prompt must not be empty",
        )
        .map(Mode::Prompt);
    let goal = short('g')
        .long("goal")
        .help("Start a provider goal")
        .argument::<String>("GOAL")
        .guard(|text| !text.trim().is_empty(), "The goal must not be empty")
        .map(Mode::Goal);
    let mode = construct!([prompt, goal]);
    let run = construct!(Command::Run(provider, mode, local));

    construct!([hello, help, auth, default, sudo, shell_init, run])
        .to_options()
        .descr(env!("CARGO_PKG_DESCRIPTION"))
        .version(env!("CARGO_PKG_VERSION"))
}

fn parsed(args: &[&OsStr]) -> Result<Command, u8> {
    cli()
        .run_inner(Args::from(args).set_name("ai"))
        .map_err(|failure| {
            failure.print_message(100);
            if failure.exit_code() == 0 {
                0
            } else {
                eprintln!("\n{USAGE}");
                2
            }
        })
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();

    let result = match args.as_slice() {
        [internal, socket] if *internal == "__momose_mcp" => {
            tools::serve_mcp(socket.as_ref()).map(|()| 0)
        }
        [internal, rc] if *internal == "__momose_sudo_bash" => sudo::start_bash(rc.as_ref()),
        _ => match parsed(&args) {
            Ok(Command::Hello { name }) => {
                println!("Hello, {name}!");
                Ok(0)
            }
            Ok(Command::Help { command }) => {
                let mut args: Vec<_> = command.as_deref().map(OsStr::new).into_iter().collect();
                args.push(OsStr::new("--help"));
                Ok(parsed(&args).err().unwrap_or(0))
            }
            Ok(Command::Auth(action, provider)) => sudo::isolate().and_then(|()| {
                provider.authenticate(action)?;
                config::update(provider, action)?;
                println!("{} {}", provider, action.past_tense());
                Ok(0)
            }),
            Ok(Command::Sudo(action)) => sudo::manage(action),
            Ok(Command::Default(Some(provider))) => config::set_default(provider).map(|()| {
                println!("{provider}");
                0
            }),
            Ok(Command::Default(None)) => config::default_provider().map(|provider| {
                match provider {
                    Some(provider) => println!("{provider}"),
                    None => println!("No default provider is set"),
                }
                0
            }),
            Ok(Command::ShellInit) => {
                print!("{}", shell_integration::BASH_INIT);
                Ok(0)
            }
            Ok(Command::Run(provider, mode, local)) => {
                config::resolve(provider).and_then(|provider| session::run(provider, mode, local))
            }
            Err(code) => Ok(code),
        },
    };

    match result {
        Ok(code) => code.into(),
        Err(error) => {
            eprintln!("ai: {error:#}");
            ExitCode::FAILURE
        }
    }
}
