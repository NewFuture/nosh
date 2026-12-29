fn main() {
    // SAFETY: this is the first operation in main, before any threads start.
    unsafe { nosh_cli::run() }
}
