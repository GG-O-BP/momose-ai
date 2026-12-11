# momose-ai

Rust와 Clap으로 만든 CLI 프로젝트입니다. 실행하려면 Rust stable과 Cargo가 필요합니다.

## 실행

```sh
cargo run -- --help
cargo run -- --version
cargo run -- hello Rust
```

예제 명령 `hello`는 이름을 생략하면 `Hello, world!`를 출력합니다. 새 명령은 `src/main.rs`의 `Command`에 추가할 수 있습니다.

## 개발 중 검사

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
