//! `helion-issue-op-cert`, see [`helion_cli::issue`].

fn main() {
    std::process::exit(helion_cli::run_process(|args, deps| {
        Box::pin(helion_cli::issue::run(args, deps))
    }));
}
