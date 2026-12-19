use std::process::ExitCode;

fn main() -> ExitCode {
    eprintln!(
        "{} 노드는 아직 구현되지 않았습니다.",
        env!("CARGO_PKG_NAME")
    );
    ExitCode::FAILURE
}
