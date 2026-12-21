#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = agent_talk::cli::run(args).await {
        eprintln!("Error: {err}");
        std::process::exit(1);
    }
}
