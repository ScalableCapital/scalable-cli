use scalable_cli::{print_human_error, run};

fn main() {
    if let Err(err) = run() {
        std::process::exit(print_human_error(&err));
    }
}
