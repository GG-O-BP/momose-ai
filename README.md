# momose-ai

`momose-ai`는 Codex, Claude Code, Google Antigravity, Grok Build와 로컬 LLM을 현재 Linux 터미널에서 실행하는 Rust CLI입니다. 실행 파일 이름은 `ai`입니다.

`ai`를 호출한 디렉터리에 대화형 Bash를 엽니다. 에이전트가 프롬프트에 실제로 입력하는 명령과 실행 결과를 같은 화면에서 볼 수 있습니다. 에이전트가 질문하면 그 자리에서 답하고, 에이전트가 대화형 프로그램을 열면 같은 화면에서 이어서 조작할 수 있습니다.

## 설치 및 시작

Linux, Bash 5.1 이상, Rust stable과 Cargo가 필요합니다. 클라우드 공급자를 사용할 때는 해당 공식 CLI를 설치해 `PATH`에 추가합니다.

```sh
cargo install --locked --git https://github.com/GG-O-BP/momose-ai.git
source <(command ai shell-init)
ai auth login gpt
ai -p '현재 작업 디렉터리를 출력해'
```

위 예시는 `codex`를 사용합니다. `ai`가 검색되지 않으면 Cargo 실행 파일 디렉터리(기본값 `~/.cargo/bin`)가 `PATH`에 있는지 확인합니다. 이 저장소를 이미 클론했다면 저장소 루트에서 `cargo install --path . --locked`로 설치할 수 있습니다.

`source <(command ai shell-init)`를 `~/.bashrc`에 추가하면 새 Bash 세션에서 디렉터리 연동을 사용할 수 있습니다. 연동된 Bash에서 `ai -p '프로젝트 폴더로 이동해'`를 실행하면, 이동 후 그 폴더의 프롬프트에서 바로 입력을 이어갑니다.

| 공급자 | 실행 환경 | 세션 인터페이스 |
| --- | --- | --- |
| `gpt` | [Codex CLI](https://learn.chatgpt.com/docs/codex/cli) · `codex` | App Server, 동적 도구, 스레드 목표 |
| `claude` | [Claude Code](https://code.claude.com/docs/en/setup) · `claude` | Stream JSON, MCP, `/goal` |
| `gemini` | [Google Antigravity CLI](https://antigravity.google/docs/getting-started/?tab=cli) · `agy` | ACP, MCP, `/goal` |
| `grok` | [Grok Build](https://github.com/xai-org/grok-build) · `grok` | ACP, MCP, `/goal` |
| `local` | [vLLM](https://docs.vllm.ai/en/stable/serving/online_serving/openai_compatible_server/) 또는 [Ollama](https://docs.ollama.com/api/openai-compatibility) 등 | OpenAI 호환 Chat Completions, 도구 호출 |

## 사용법

```sh
ai -p '현재 디렉터리의 파일 목록을 확인해'
ai -p '작업 경로를 먼저 물어보고, 답을 받으면 그 경로를 출력해'
ai --provider gpt --goal '프로젝트의 테스트를 실행하고 결과와 종료 상태를 확인하면 완료야'
ai default
ai default gpt
ai auth logout gpt
```

- `-p` 또는 `--prompt`는 에이전트에 첫 작업 지시를 보냅니다.
- `-g` 또는 `--goal`은 공급자의 목표 기능으로 작업을 시작합니다.
- `ai default`는 현재 기본 공급자를 표시하고, `ai default <gpt|claude|gemini|grok|local>`은 기본 공급자를 지정합니다.
- `ai auth login <gpt|claude|gemini|grok>`과 `ai auth logout <gpt|claude|gemini|grok>`은 공식 CLI의 로그인과 로그아웃을 사용합니다. Gemini는 Google 계정으로 로그인하며, 로그아웃 시 Antigravity의 대화형 `/logout`을 사용합니다.
- `ai --help`는 모든 명령을, `ai --version`은 설치된 버전을 표시합니다. `ai hello`로 실행 파일을 간단히 확인할 수 있습니다.

기본 공급자가 비어 있으면 처음 로그인이 확인된 공급자가 기본값이 됩니다. 실행할 때 `--provider`를 지정하면 해당 실행에서 그 공급자를 사용합니다. 기본 공급자에서 로그아웃하면 기본값이 지워집니다. 기본값은 `${XDG_CONFIG_HOME:-$HOME/.config}/momose-ai/default-provider`에 저장되며, 각 공식 CLI가 자격 증명을 관리합니다.

## 로컬 LLM

도구 호출을 지원하는 모델을 OpenAI 호환 Chat Completions 서버에서 실행한 뒤 `local` 공급자로 연결합니다. vLLM을 사용할 때는 모델에 맞는 도구 파서와 자동 도구 선택을 활성화합니다. [vLLM 도구 호출 설정](https://docs.vllm.ai/en/stable/features/tool_calling/)

### 한 번 실행하기

`--base-url`에는 `/v1`까지 포함한 API 주소를, `--model`에는 서버에 등록된 모델 ID를 입력합니다. 아래 예시는 같은 머신의 vLLM이 `qwen4-35b-a3b`를 제공하는 경우입니다.

```sh
ai --provider local --base-url http://127.0.0.1:8000/v1 --model qwen4-35b-a3b \
  -p 'pwd를 실행하고 현재 경로를 알려줘'
```

로컬 세션은 `-p`로 시작합니다. 서버가 Bearer 인증을 요구하면 `MOMOSE_AI_LOCAL_API_KEY` 환경변수에 키를 설정합니다.

### 연결 설정 저장하기

`${XDG_CONFIG_HOME:-$HOME/.config}/momose-ai/local.json`에 서버 주소와 모델을 저장하면 매번 옵션을 입력할 필요가 없습니다.

```json
{
  "base_url": "http://127.0.0.1:8000/v1",
  "model": "qwen4-35b-a3b"
}
```

`--base-url`과 `--model`을 지정하면 해당 실행에는 옵션 값이 우선합니다. 주소를 따로 설정하지 않으면 Ollama 기본 주소인 `http://127.0.0.1:11434/v1`을 사용합니다.

```sh
ai --provider local -p 'pwd를 실행하고 현재 경로를 알려줘'
ai default local
ai -p '현재 작업 디렉터리를 확인해'
```

`ai default`로 현재 기본 공급자를 확인하고, `ai default gpt`처럼 공급자 이름을 지정해 바꿀 수 있습니다.

## 터미널 조작

- 설치 프로그램의 `y/n`이나 실행 중인 대화형 프로그램의 입력은 해당 프로그램이 사용 중인 Bash PTY로 전달됩니다.
- `ai -p 'SSH로 서버에 연결해 줘'`처럼 대화형 프로그램을 열면 직접 조작할 수 있습니다. 프로그램을 종료하면 호출한 셸에서 바로 입력을 이어갑니다.
- 에이전트의 질문이 표시되면 답을 입력합니다. 선택지가 있으면 번호로 고를 수 있습니다.
- `Ctrl+]`로 셸에 직접 입력하거나 에이전트에게 입력권을 돌려줍니다. 두 입력 대상이 동시에 대기할 때는 화면에 현재 대상이 표시됩니다.
- `Ctrl+C`로 취소합니다. 종료하면 호출한 셸로 돌아갑니다. Bash 연동을 사용하면 성공한 작업의 최종 디렉터리가 호출한 셸에 적용됩니다.
- 파일이나 디렉터리를 찾을 때는 이름 검색 결과를 확인한 뒤 관련 후보에서 파일 내용을 검색합니다. 작업에 필요하면 홈이나 `/`까지 범위를 넓힙니다.
- 실행 중인 일반 `find`, 재귀 `grep`, `rg` 검색에는 기본 15초 한도가 적용됩니다. `run_shell`의 `timeout_seconds`로 다른 한도를 지정하거나, 검색을 끝까지 실행해야 할 때 `0`을 지정할 수 있습니다. 시간 초과 시 같은 Bash 세션에서 부분 출력과 시간 초과 결과를 받습니다. 명령이 출력 없이 오래 실행되면 화면에 경과 시간도 표시됩니다.

종료 코드는 완료 `0`, 실패 `1`, 인자 오류 `2`, Ctrl+C 취소 `130`입니다. SSH처럼 실행을 넘겨받은 대화형 프로그램은 그 프로그램의 종료 코드를 반환합니다.

## sudo 자동 인증

기본값은 꺼짐입니다. 사용하려면 에이전트를 시작하기 전 일반 터미널에서 아래 명령을 순서대로 실행합니다. 설정과 활성화 시 각각 경고를 읽고 `yes`를 입력해야 합니다. 입력 내용은 화면에 표시되지 않습니다.

```sh
ai sudo set
ai sudo enable
ai sudo status
ai -p 'sudo id -u를 실행해'
```

- `ai sudo set`에서 현재 계정의 sudo 비밀번호를 두 번 입력합니다. 비밀번호를 새로 설정하면 자동 인증이 꺼집니다. 비밀번호를 프롬프트, 명령행 인자, 에이전트의 질문에 입력하지 마세요.
- `ai sudo enable`을 실행하면 같은 Linux 세션 키링을 공유하는 터미널에서 이후 시작하는 모든 공급자의 `-p`와 `-g` 작업에 적용됩니다.
- `ai sudo disable`은 자동 인증을 끕니다. `ai sudo clear`는 자동 인증을 끄고 비밀번호도 삭제합니다. 이미 실행 중인 세션은 별도로 종료하세요.

**경고**  자동 인증을 켜면 에이전트가 별도 승인 없이 sudo 정책이 허용한 모든 관리자 명령을 실행할 수 있습니다. 실수나 악의적인 지시에 의해 파일이 삭제되거나 시스템이 변경될 수 있습니다. 원래 로그인 키링을 공유하는 다른 프로그램은 저장된 비밀번호를 읽을 수 있습니다. 관리자 권한을 얻은 프로그램으로부터 비밀번호를 완전히 보호할 수 없습니다.

비밀번호와 활성화 상태는 Linux의 [세션 키링](https://man7.org/linux/man-pages/man7/session-keyring.7.html)에 저장되며 키링이 사라지면 다시 설정해야 합니다. 전용 세션 키링을 지원하지 않는 환경에서는 이 기능을 사용할 수 없습니다. Bash와 공급자 프로세스는 원래 키링에서 분리됩니다.

`ai`는 에이전트를 시작하기 전에 전용 터미널에서 `/usr/bin/sudo -S -v`로 인증합니다. 비밀번호는 해당 프로세스의 전용 파이프로만 보내며 명령문, 환경변수, 설정 파일, 에이전트 메시지에 넣지 않습니다. 터미널에 표시된 비밀번호 요청에는 자동으로 입력하지 않습니다. 시작할 때 인증에 실패하면 작업을 중단하고 자동 인증을 끕니다.

같은 터미널에서 [sudo 인증 기록](https://man7.org/linux/man-pages/man5/sudoers.5.html)을 재사용할 수 있어야 합니다. 실행 중 30초마다 `sudo -n -v`로 갱신합니다. 인증 기록을 공유하는 범위는 시스템 정책에 따르며 `timestamp_type=global`이면 다른 터미널에도 영향을 줍니다. 인증 기록을 무효화하는 `sudo -k`, 별도 터미널이나 SSH 서버, 추가 인증이 필요한 정책에서는 자동 인증이 적용되지 않을 수 있습니다. `ai`는 sudo 권한이나 시스템 설정을 변경하지 않습니다.

## 개발

통합 테스트는 Python 3, Bash, Linux PTY와 공급자 테스트 대역을 사용합니다. 공급자의 인증 및 세션 연결, 기본 공급자 변경, 명령과 질문의 입력 경로, 취소 후 터미널 복구를 검사합니다.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## 라이선스

이 프로젝트는 [MIT 라이선스](LICENSE)를 따릅니다.
