# momose-ai

`momose-ai`는 Codex, Claude Code, Google Antigravity, Grok Build를 현재 Linux 터미널에서 실행하는 Rust CLI입니다. 실행 파일 이름은 `ai`입니다.

`ai`를 호출한 디렉터리에 대화형 Bash를 엽니다. 에이전트가 프롬프트에 실제로 입력하는 명령과 실행 결과를 같은 화면에서 볼 수 있습니다. 에이전트가 질문하면 그 자리에서 답하고, 에이전트가 대화형 프로그램을 열면 같은 화면에서 이어서 조작할 수 있습니다.

## 설치 및 시작

Linux, Bash 5.1 이상, Rust stable과 Cargo가 필요합니다. 사용할 공급자의 공식 CLI도 설치해 `PATH`에 추가합니다.

```sh
cargo install --locked --git https://github.com/GG-O-BP/momose-ai.git
source <(command ai shell-init)
ai auth login gpt
ai -p '현재 작업 디렉터리를 출력해'
```

위 예시는 `codex`를 사용합니다. `ai`가 검색되지 않으면 Cargo 실행 파일 디렉터리(기본값 `~/.cargo/bin`)가 `PATH`에 있는지 확인합니다. 이 저장소를 이미 클론했다면 저장소 루트에서 `cargo install --path . --locked`로 설치할 수 있습니다.

`source <(command ai shell-init)`를 `~/.bashrc`에 추가하면 새 Bash 세션에서 디렉터리 연동을 사용할 수 있습니다. 연동된 Bash에서 `ai -p '프로젝트 폴더로 이동해'`를 실행하면, 이동 후 그 폴더의 프롬프트에서 바로 입력을 이어갑니다.

| 공급자 | 공식 CLI | 세션 인터페이스 |
| --- | --- | --- |
| `gpt` | [Codex CLI](https://learn.chatgpt.com/docs/codex/cli) · `codex` | App Server, 동적 도구, 스레드 목표 |
| `claude` | [Claude Code](https://code.claude.com/docs/en/setup) · `claude` | Stream JSON, MCP, `/goal` |
| `gemini` | [Google Antigravity CLI](https://antigravity.google/docs/getting-started/?tab=cli) · `agy` | ACP, MCP, `/goal` |
| `grok` | [Grok Build](https://github.com/xai-org/grok-build) · `grok` | ACP, MCP, `/goal` |

## 사용법

```sh
ai -p '현재 디렉터리의 파일 목록을 확인해'
ai -p '작업 경로를 먼저 물어보고, 답을 받으면 그 경로를 출력해'
ai --provider gpt --goal '프로젝트의 테스트를 실행하고 결과와 종료 상태를 확인하면 완료야'
ai auth logout gpt
```

- `-p` 또는 `--prompt`는 에이전트에 첫 작업 지시를 보냅니다.
- `-g` 또는 `--goal`은 공급자의 목표 기능으로 작업을 시작합니다.
- `ai auth login <gpt|claude|gemini|grok>`과 `ai auth logout <gpt|claude|gemini|grok>`은 공식 CLI의 로그인과 로그아웃을 사용합니다. Gemini는 Google 계정으로 로그인하며, 로그아웃 시 Antigravity의 대화형 `/logout`을 사용합니다.
- `ai --help`는 모든 명령을, `ai --version`은 설치된 버전을 표시합니다. `ai hello`로 실행 파일을 간단히 확인할 수 있습니다.

기본 공급자가 비어 있으면 처음 로그인이 확인된 공급자가 기본값이 됩니다. 실행할 때 `--provider`를 지정하면 해당 실행에서 그 공급자를 사용합니다. 기본 공급자에서 로그아웃하면 기본값이 지워집니다. `ai`는 선택된 공급자만 `${XDG_CONFIG_HOME:-$HOME/.config}/momose-ai/default-provider`에 저장하고, 각 공식 CLI가 자격 증명을 관리합니다.

## 터미널 조작

- 설치 프로그램의 `y/n`이나 실행 중인 대화형 프로그램의 입력은 해당 프로그램이 사용 중인 Bash PTY로 전달됩니다.
- `ai -p 'SSH로 서버에 연결해 줘'`처럼 대화형 프로그램을 열면 직접 조작할 수 있습니다. 프로그램을 종료하면 호출한 셸에서 바로 입력을 이어갑니다.
- 에이전트의 질문이 표시되면 답을 입력합니다. 선택지가 있으면 번호로 고를 수 있습니다.
- `Ctrl+]`로 셸에 직접 입력하거나 에이전트에게 입력권을 돌려줍니다. 두 입력 대상이 동시에 대기할 때는 화면에 현재 대상이 표시됩니다.
- `Ctrl+C`로 취소합니다. 종료하면 호출한 셸로 돌아갑니다. Bash 연동을 사용하면 성공한 작업의 최종 디렉터리가 호출한 셸에 적용됩니다.

종료 코드는 완료 `0`, 실패 `1`, 인자 오류 `2`, Ctrl+C 취소 `130`입니다. SSH처럼 실행을 넘겨받은 대화형 프로그램은 그 프로그램의 종료 코드를 반환합니다.

## 개발

통합 테스트는 Python 3, Bash, Linux PTY와 공급자 테스트 대역을 사용합니다. 네 공급자의 인증 및 세션 연결, 명령과 질문의 입력 경로, 취소 후 터미널 복구를 검사합니다.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
