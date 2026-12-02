//! Query the tray via the production client for the headless desktop suite.
fn main() -> std::process::ExitCode {
    let Some(command) = std::env::args().nth(1) else { return std::process::ExitCode::FAILURE };
    match flatshot::ipc::query(&command, std::time::Duration::from_secs(2)) {
        Some(reply) => {
            println!("{reply}");
            std::process::ExitCode::SUCCESS
        }
        None => std::process::ExitCode::FAILURE,
    }
}
