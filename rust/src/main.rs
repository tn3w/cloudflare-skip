use serde_json::{Map, Value};
use std::process::ExitCode;

const USAGE: &str =
    "usage: cloudflare-skip [--turnstile] [--sitekey KEY] [--action ACTION] <url>";

#[tokio::main]
async fn main() -> ExitCode {
    let mut url = None;
    let mut turnstile = false;
    let mut render = Map::new();
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--turnstile" => turnstile = true,
            "--sitekey" | "--action" => {
                let value = arguments.next().unwrap_or_default();
                render.insert(argument[2..].into(), Value::String(value));
            }
            _ if argument.starts_with('-') => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
            _ => url = Some(argument),
        }
    }
    let Some(url) = url else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };

    if turnstile || render.contains_key("sitekey") {
        let render = render
            .contains_key("sitekey")
            .then_some(Value::Object(render));
        return match cloudflare_skip::solve_turnstile(&url, render.as_ref()).await {
            Ok(token) => print_success(&token),
            Err(error) => print_failure(error),
        };
    }

    match cloudflare_skip::get(&url).await {
        Ok(page) => {
            println!("{}", page.body);
            eprintln!("{}", page.status);
            ExitCode::from(u8::from(page.status >= 400))
        }
        Err(error) => print_failure(error),
    }
}

fn print_success(output: &str) -> ExitCode {
    println!("{output}");
    ExitCode::SUCCESS
}

fn print_failure(error: cloudflare_skip::Error) -> ExitCode {
    eprintln!("cloudflare-skip: {error}");
    ExitCode::FAILURE
}
