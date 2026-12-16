use std::{env, panic, process::ExitCode};

#[path = "src/lib.rs"]
mod subject;

fn main() -> ExitCode {
    let mut values = Vec::new();
    for arg in env::args_os().skip(1) {
        let Some(value) = arg.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            return ExitCode::from(2);
        };
        values.push(value);
    }

    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let result = panic::catch_unwind(|| subject::sum(&values));
    panic::set_hook(hook);

    let Ok(total) = result else {
        return ExitCode::from(42);
    };
    println!("{total}");
    ExitCode::SUCCESS
}
