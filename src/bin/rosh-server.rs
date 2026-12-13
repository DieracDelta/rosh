//! rosh-server: started over ssh by `rosh`; serves one session.

fn main() -> std::process::ExitCode {
    rosh::server::cli::main()
}
