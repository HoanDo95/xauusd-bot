use gold_signal_bot::exness_api_exporter::{parse_run_options, run};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match parse_run_options(&args) {
        Ok(options) => run(options).await,
        Err(err) => Err(err),
    };
    if let Err(err) = result {
        eprintln!("exness_api_exporter error: {err}");
        std::process::exit(1);
    }
}
