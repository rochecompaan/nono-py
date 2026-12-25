use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("nono-py-supervisor {}", nono_py_exec::PROTOCOL_VERSION);
        return ExitCode::SUCCESS;
    }
    eprintln!("nono-py-supervisor is started by nono_py and has no public interface");
    ExitCode::from(2)
}
