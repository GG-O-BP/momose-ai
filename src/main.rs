use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print a greeting.
    Hello {
        #[arg(default_value = "world")]
        name: String,
    },
}

fn main() {
    match Cli::parse().command {
        Command::Hello { name } => println!("Hello, {name}!"),
    }
}
