fn main() {
    if let Err(error) = refract::run() {
        refract::logging::error(
            "refract exited with an error",
            &[("error", error.to_string())],
        );
        std::process::exit(1);
    }
}
