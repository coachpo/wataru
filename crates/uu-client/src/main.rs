#[tokio::main]
async fn main() -> std::process::ExitCode {
    uu_runtime::run(uu_runtime::Role::Client).await
}
