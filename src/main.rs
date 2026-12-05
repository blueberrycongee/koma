fn main() -> std::process::ExitCode {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,koma=info,nsh_platform_macos=warn"),
    )
    .format_timestamp_millis()
    .init();
    koma::run()
}
