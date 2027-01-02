//! `helion-run <command> [args...]`, see [`helion_cli::run`].

fn main() {
    std::process::exit(helion_cli::run_process(|args, deps| {
        Box::pin(helion_cli::run::run(args, deps))
    }));
}
