<h1 align="center">ApolloOffice</h1>

<p align="center">
  A small office of AI workers that turns GitHub issues into verified pull
  requests, on your own computer and with your own accounts.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-supported-2b2b2b" alt="Windows, macOS and Linux">
  <img src="https://img.shields.io/badge/status-beta-cc785c" alt="Status: beta">
  <img src="https://img.shields.io/badge/Rust-single%20binary-B7410E?logo=rust&amp;logoColor=white" alt="Rust, single binary">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue" alt="License: AGPL-3.0"></a>
</p>

<p align="center"><a href="https://office.apollonet.dev">Website</a></p>

## Fork development status

This is an active development fork of [Silvertree2010/ApolloOffice](https://github.com/Silvertree2010/ApolloOffice), focused on evidence-based software engineering automation and operational reliability. Upstream authorship and AGPL-3.0 licensing are preserved. The beta description and screenshots do not certify production acceptance or a new fork release.

| Area | Development focus |
| :--- | :--- |
| Workflow | Verified issue-to-PR automation and regression evidence |
| Reliability | Durable recovery, identity validation and safe handling of external effects |
| Quality | Test-first development, CI/CD and reviewable changes |
| Distribution | Fork-specific security, signed update requirements and controlled release acceptance |

- [Operational roadmap](docs/operational-roadmap.md) · [Development continuity](ApolloOffice_Roadmap_Codex.md)
- [Architecture and interface overview](docs/pixel-office.md) · [Engineering rules](AGENTS.md) · [Engineering learning register](docs/engineering-learning-register.md)
- [Installation](#install) · [Fork security](docs/fork-security.md) · [Fork updates](docs/fork-updates.md)
- [Pull requests](https://github.com/croquete1/ApolloOffice/pulls) · [CI evidence](https://github.com/croquete1/ApolloOffice/actions) · [License](LICENSE)

The operational roadmap is the authoritative source for acceptance status. Do not install upstream release binaries over a customised fork installation; consult the fork security and update documentation first.

![The pixel-art office, with worker stations, queue, pull requests and activity log](docs/images/office.png)

ApolloOffice keeps the pixel-art office alongside live agent and task metrics,
the staged test-first pipeline, queue, pull requests, activity, 24-hour
productivity and machine resources. The task and repository filters use live
records, and the modules avoid rebuilding unchanged lists.

For details about the pixel office and issue-to-PR workflow, see
[the interface documentation](docs/pixel-office.md).

Add any GitHub repository. ApolloOffice picks up its bug reports (or hunts for
bugs itself), reproduces them, writes a fix with a regression test, proves the
test fails without the fix and passes with it, runs the project's tests,
reviews the change and opens a pull request. Nothing goes through a server of
ours.

> [!WARNING]
> ApolloOffice is in beta. Expect bugs, and please
> [report them](https://github.com/Silvertree2010/ApolloOffice/issues).

> [!NOTE]
> Every pull request waits for your approval by default, with the diff, the
> proof and an editable PR text. You can switch a repository to submit on its
> own.

For optional free-model authors with Codex/Claude subscription review, see
[the free-first guide](docs/free-first.md).

## What's inside

- **A fixed pipeline** of small workers: Scout, Guard, Vet, Hunter, Repro,
  Fixer, CI, Reviewer, Submit and Watcher, each at its own desk.
- **Proof, not trust.** ApolloOffice itself checks that the test is red
  without the fix and green with it, and that your test command passes.
- **Any provider per worker.** Claude Code or Codex with your own login, or
  Claude, OpenAI and Gemini with an API key, or a local model through Ollama.
  Click the gear on a worker's card to change it.
- **Docker isolation** on this computer or any machine you reach with `ssh`.
  The GitHub token never leaves your computer.
- **Watcher** follows your open PRs: merges, change requests from maintainers
  and reviewers with write access, and merge conflicts, which it rebases on
  its own.
- **PR Steward** reconciles open PRs and shows their next action. Review fixes,
  rebases and rechecks are scheduled before new issue fixes; a rejected issue
  can return to triage after its author updates it. Review routing and merges
  of existing PRs remain explicit per-repository settings.
- **Feature mode** (per repository, off by default): Scout and Vet also pick
  small, clearly specified feature requests. A Planner checks the feature is
  still missing, Fixer builds it test-first, and the PR closes the issue.
- **API** for bug reports from your own tools (error trackers, CI, scripts):
  `POST /v1/report` with a token from Settings. Reports go through Guard and
  Vet like issues.
- **Error trackers and CI**: Sentry and GlitchTip alerts arrive through a
  webhook link from Settings, and a failed GitHub Actions run can report itself
  (see below). The same error lands in one report.
- **Costs** per job, worker and repository, a daily budget in USD for API keys
  (overall or per repository), and a table of which model gets merged how often
  at what cost, with a hint when a cheaper one does as well.
- **Qwen-first Fixer with fallback**: set Fixer to `ollama:qwen3:8b` and
  Complex bugs + fallback to `codex:gpt-6.1-luna`. With the toggle enabled,
  ordinary work starts on Qwen and moves to Codex after a model error, invalid
  answer, or failed verification, CI or review. Complex jobs start on the
  configured Codex model; the independent Reviewer remains a separate worker.
  Costs shows first-pass acceptances, escalations, gate failures and average
  attempt time over 90 days. It stores model and timing metadata, not issue text.
- **Sign in** with a one-time link or your Google account, notifications by
  ntfy or Discord, and automatic updates.

## Install

You need `git` (on Windows: Git for Windows), the [GitHub CLI][gh] logged in
with `gh auth login`, and at least one provider: [Claude Code][cc] or Codex
logged in, an API key, or Ollama. Docker is recommended.

**Customized fork installation:** this fork publishes its own signed Linux x64 releases, independent of the official ApolloOffice channel. Do **not** install the official ApolloOffice release over this fork: it would replace our customizations. For the signed channel and its verification requirements, see [Fork updates](docs/fork-updates.md). To compile this fork manually, use a Rust toolchain with Cargo:

```sh
git clone https://github.com/croquete1/ApolloOffice.git
cd ApolloOffice
cargo build --release --locked
```

Start the compiled executable from this repository: `./target/release/apollo-office` on Linux/macOS or `.\\target\\release\\apollo-office.exe` in Windows PowerShell.

For an existing installation, **first stop the running application and back up its data directory**. Keep the previous executable until the customized build has been verified; preserve any existing `--data` path, OAuth environment variables and autostart configuration. Replacing only the binary does not revoke an exposed Google OAuth credential.

See [Fork security and configuration](docs/fork-security.md) for safe updates and OAuth credential rotation.

### Worker com Node.js 24 (FixFlow)

Este fork fixa Node.js **24.22.3** na definição da imagem Docker do ApolloOffice e verifica
o arquivo através dos SHA-256 oficiais. Não depende do Node 20 do Debian.

**Antes de instalar a versão corrigida**, selecione **Pause office** na aplicação
antiga e confirme que todos os jobs ativos terminaram (`apollo-office status`
deve indicar `0 running`). Desative temporariamente novos hunts do FixFlow.
Só depois inicie a atualização assinada para 0.10.3. O serviço chama
`ensure` no arranque e pode reconstruir o worker **antes** de voltar a gravar
as definições de **Machines → This computer**.

A alteração à definição da imagem muda o seu identificador e desencadeia
a reconstrução e recriação do contentor `apollo-office` no arranque.
Depois de a aplicação regressar, confirme em **Machines → This computer** as
definições do worker e grave-as novamente, se necessário. Os volumes nomeados
`apollo-office-work` e `apollo-office-cargo` são preservados; as alterações
feitas manualmente **dentro do contentor** não são preservadas.

Se a construção da nova imagem falhar, a aplicação deverá preservar o
contentor anterior. Não reative os hunts enquanto a versão Node dentro
do worker não for confirmada.

Confirme com `docker exec apollo-office node -v` e
`docker exec apollo-office npm -v` (adicione `sudo` se necessário):
o contentor deve utilizar Node `v24.22.3` e o npm incluído no Node 24.
**Não reconstrua com jobs ativos.**

It prints a one-time login link. Open it and follow the setup: add a machine,
add a repository, check its test command.

```sh
apollo-office login-link      # new login link (10 minutes)
apollo-office autostart on    # start at login (Windows, macOS, Linux)
apollo-office status
```

Options: `--port` (default 47300), `--data <folder>`.

## Report failed CI runs

Add a workflow that sends failed runs of your CI on the default branch to the
office. The office has to be reachable from GitHub, for example through a
tunnel. Store its address and an API token as repository secrets.

```yaml
on:
  workflow_run:
    workflows: [CI]
    types: [completed]
jobs:
  report:
    if: github.event.workflow_run.conclusion == 'failure'
    runs-on: ubuntu-latest
    permissions:
      actions: read
    steps:
      - uses: Silvertree2010/ApolloOffice/report@main
        with:
          url: ${{ secrets.APOLLO_OFFICE_URL }}
          token: ${{ secrets.APOLLO_OFFICE_TOKEN }}
```

## Fork-specific security

This fork has a separate update policy: unattended downloads from the official
ApolloOffice release channel are disabled, even if an older configuration had
automatic updates enabled. Only an explicitly configured HTTPS release channel
with its own Ed25519 signing key may supply updates.

Google account linking now requires credentials belonging to your own Google
OAuth application, supplied through environment variables. The previously
embedded client secret must be rotated at its provider; removing it from current
source does not remove it from Git history.

See [Fork security and configuration](docs/fork-security.md) for the setup
and manual update procedure.

## AI disclosure

Every commit carries `Co-Authored-By` trailers for the models that worked on
it, and every PR text says it was generated with AI by ApolloOffice. This is
always on: many projects require it, and hiding it can get you banned.

## License

[AGPL-3.0](LICENSE)

[gh]: https://cli.github.com
[cc]: https://claude.com/claude-code

### Pull Requests em português (FixFlow)

Em **Repos → croquete1/FixFlow-novo**, escolher **PR language →
Português de Portugal (PT-PT)** e gravar. O idioma é uma definição de cada
repositório, persistida e incluída na exportação/importação de configurações.
O valor predefinido para os restantes repositórios continua a ser inglês.

Em PT-PT, o ApolloOffice usa secções de PR em português, traduz o aviso de
assistência de IA sem o remover e instrui o modelo a produzir título e textos
em português europeu. As palavras-chave técnicas `Fixes #N`/`Closes #N`
e `Co-Authored-By` mantêm-se para integração com GitHub. O modelo da PR
do FixFlow, quando existir, deve ter secções em PT-PT; uma resposta do modelo
com cabeçalhos ingleses é rejeitada a favor do corpo determinístico.

A geração por modelos não garante a deteção de todas as expressões inglesas
em prosa: rever sempre o conteúdo final quando a língua for um requisito
contratual. Nenhuma alteração neste fluxo autoriza `merge` ou `deploy`.
