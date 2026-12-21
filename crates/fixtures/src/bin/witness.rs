fn main() {
    if let Err(error) = fixtures::witness::run_from_env() {
        eprintln!("witness: {error}");
        std::process::exit(2);
    }
}
