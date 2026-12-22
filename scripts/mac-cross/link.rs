//! rustc emits Windows paths into response files. ld64.lld parses these as Unix
//! shell escapes, silently dropping every '\'. Normalize both response files
//! and plain arguments, without invoking a shell or changing import resolution.
use std::{
    env, fs,
    process::{Command, ExitCode},
};

fn main() -> std::io::Result<ExitCode> {
    let mut ld = Command::new(env::var_os("NETBURROW_LLD").expect("NETBURROW_LLD"));
    let mut responses = Vec::new();
    for arg in env::args().skip(1) {
        if let Some(path) = arg.strip_prefix('@') {
            let text = fs::read_to_string(path)?;
            let normalized = format!("{path}.darwin");
            fs::write(&normalized, text.replace('\\', "/"))?;
            ld.arg(format!("@{normalized}"));
            responses.push(normalized);
        } else {
            ld.arg(arg.replace('\\', "/"));
        }
    }
    let status = ld.arg("--error-limit=0").status()?;
    for response in responses {
        let _ = fs::remove_file(response);
    }
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
