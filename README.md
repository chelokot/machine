# machine

Declarative, self-recording Fedora Silverblue workstation.

Every layer of a machine is described by public, content-addressed artifacts that CI rebuilds on a schedule, and changes made by hand flow back into this repository automatically.

| Layer | Source of truth | Built by | Applied by |
| --- | --- | --- | --- |
| Host OS | `image/` (bootc, on top of `quay.io/shadowblue/main(-nvidia)`) | `image.yml`, daily | `bootc`/`rpm-ostree` staged updates |
| User environment | `flake.nix`, `home/` (home-manager) | `nix.yml`, `flake.lock` updated weekly | `machine sync`, hourly |
| Agent instructions | `home/agents/header.md`, `home/agents/AGENTS.md`, `home/agents/answers.md` + private [`chelokot/agents-private`](https://github.com/chelokot/agents-private) | concatenated by home-manager activation into `~/.codex/AGENTS.md`, `~/.claude/CLAUDE.md`, `~/.config/opencode/AGENTS.md`, and split in two into `~/.gemini/GEMINI.md` and `~/.gemini/AGENTS.md` for Antigravity's 24,000-byte rule file limit | `machine sync` |
| Desktop state | `home/dconf/*.ini`, `home/flatpaks.txt`, `home/gnome-extensions.txt` | captured from the machine | `machine sync` |
| Dev container | [`chelokot/dev`](https://github.com/chelokot/dev) | daily | Podman Quadlet, a newer image starts in a new container while old ones finish |

## Principles

- **Declared, not remembered.** Package lists, flatpaks, remotes, GNOME settings and extensions are plain text manifests. Nix and the image builds only read them.
- **Recorded, not retyped.** `dnf`/`pipx`/`npm -g` in the container and `rpm-ostree`/`flatpak` on the host are wrapped: a successful change is committed and pushed by `machine record` or `machine capture`. GNOME settings changed in the UI, app config files under `home/files` (copied to the same path in `$HOME`) and `bun add -g`/`cargo install`/`uv tool install`/`go install` results in `$HOME` are captured by the hourly sync. Capture is a three-way merge against the last state observed on that machine, so one machine never deletes what it simply has not installed yet.
- **Content-addressed and reproducible.** OCI digests for images, `flake.lock` and the Nix store for the user environment, `Cargo.lock` for the CLI.
- **Cattle containers.** The dev container is a templated Quadlet unit recreated from the image on every start. A newer image, pulled hourly, starts as a new `dev@<timestamp>` instance that takes over the `dev` name, so every new shell and launcher lands on it at once, while processes in previous instances keep running untouched; an instance is stopped once nothing runs in it, and unused images of it are removed. All state lives in `$HOME`, so there is no container state to drift into an improper state. `dev` opens a shell in it, host commands (`xdg-open`, `flatpak`, `systemctl`, `podman`, ...) are bridged through `host-spawn` and the podman socket.
- **No secrets in git.** Nothing secret is captured (dconf is captured per tracked path with volatile keys filtered), gitleaks scans every push, images are signed with cosign keyless signatures from GitHub OIDC and carry build provenance, so no signing key exists anywhere.

## New machine

From any Fedora Atomic desktop (drop locally layered packages the image already provides with `--uninstall`):

```sh
sudo rpm-ostree rebase ostree-unverified-registry:ghcr.io/chelokot/machine:nvidia   # or :main for AMD/Intel
systemctl reboot
sudo rpm-ostree rebase ostree-image-signed:docker://ghcr.io/chelokot/machine:nvidia # every update is now signature-checked
systemctl reboot
```

After the reboot Nix is available (`/nix` is bind-mounted from `/var/lib/nix`):

```sh
mv ~/.gitconfig ~/.gitconfig.pre-machine            # git config now lives in home-manager
gh auth login                                       # pushes from record/capture/sync
nix run github:chelokot/machine -- bootstrap laptop # or server
```

`bootstrap` clones this repository to `~/.local/share/machine`, activates `homeConfigurations."chelokot@<host>"` (existing dotfiles are kept as `*.backup`), adds flatpak remotes, installs declared flatpaks and GNOME extensions, and starts the dev container.

## Day to day

| Command | What it does |
| --- | --- |
| `dev` | Shell in the `dev` container in the current directory |
| `sudo dnf install foo` (in `dev`) | Installs now, records `foo` into `chelokot/dev` |
| `rpm-ostree install foo` | Layers now, records `foo` into `image/packages.txt` |
| `flatpak install ...` | Installs now, captures the flatpak list |
| `bun add -g foo`, `cargo install foo`, `uv tool install foo`, `go install foo@latest` | Installs now, the next sync records `foo` into `chelokot/dev` |
| `machine capture` | Commits current GNOME settings, app config files, extensions, flatpaks and home-installed tools |
| `machine status` | Lists programs in `$HOME` (`PATH` directories, `~/.local/opt`, `pip --user`) that no repository declares |
| `machine sync` | Capture, pull, push, `home-manager switch`, install missing flatpaks and extensions |
| `machine usage --hours 24` | Memory needed, time stalled on memory, CPU and disk, and the projects, chats and programs behind it |
| `machine run -- cargo build` | Runs a heavy command when the machine has room for it (`--gpu`, `--urgent "why"`, `--direct "why"`) |
| `machine brief` | Every machine's free room, problems, queue, busy projects and open reports |
| `machine report "the mirror is down"` | Shows a problem to every agent until `machine report --fixed <id>` |
| `systemctl --user start glab-token` | Logs `glab` in to GitLab with a 30-day token minted over SSH and revokes the previous one; runs weekly |
| `systemctl --user start aws-sso-login` | Logs the AWS CLI in to the `orn` SSO session in a headless browser with the username, password and TOTP seed stored in the keyring under `service aws-sso-login`; runs every six hours on the laptop, a failed attempt leaves `~/.local/state/aws-sso-login/failure.png` |

`machine serve`, the `loylex` user service, lets [Loylex](https://github.com/chelokot/Loylex) read this machine's state and run commands the operator approved in Telegram. It listens on port 7477 of the tailnet address only, runs commands in `dev` and accepts nothing that is not signed with the key of the Loylex gateway, whose public half is `home/loylex-gateway.pub`: `POST /status` returns CPU, GPU, memory, disks, batteries, top processes and the `dev` container, `POST /run` runs one `bash -lc` command under a timeout and returns its exit code and the last 64 KiB of output.

`machine observe`, the `machine-usage` user service, answers whether a machine is short of memory and because of what. Every 5 seconds it reads `/proc` and assigns each process to the repository it works in, the T3 Code chat that started it (`T3CODE_THREAD_ID`, else the worktree in its path; both are inherited from the parent process) and its program; memory is resident plus swapped, and CPU time includes children too short-lived to be seen. Per-minute rows are kept for 14 days, then folded into hourly rows with the same totals and peaks, in `~/.local/state/machine/usage.sqlite`. Processes killed by the kernel are recorded with their project and chat. The dashboard is on port 7478 of the tailnet address and shows every observed machine.

The same service runs a queue for heavy commands. `machine run` asks it for a place over a socket in `$XDG_RUNTIME_DIR` (so it works in `dev` too), says what it waits for, and starts the command in its own cgroup, where its processor time, memory and GPU memory are measured. The next run of the same command in the same repository is planned with what the last five needed. Commands start in order of arrival, urgent ones first, then those that usually finish within 30 seconds. Others may pass a command that does not fit yet; after ten minutes it is as important as an urgent one and room is kept for it. Commands on the GPU do not wait for the processor. When a command ends, processes it left behind are stopped; when the queue restarts, running commands keep running and register again; when there is no queue, commands just start. Every minute the service also checks that a small GPU computation finishes (on machines with `gpu.hip`), that disks have room and that the kernel reported no storage errors.

Agents are told about it in `home/agents/AGENTS.md` and get `machine brief` at the start of a session and after compaction. In projects listed in `~/.local/share/agents-private/queue-projects`, a Claude Code hook tells each agent once, next to the result of its first heavy command outside the queue, how to use it; it never stops or rewrites a command. Another hook adds `home/agents/reminder.md` next to every message to Claude Code. `machine handoff` runs around every tool call and asks a subagent whose context has grown too long to hand its work over.

Every `kubectl` call on EKS asks the AWS CLI for a token that stays valid for 14 minutes, and starting that CLI takes longer than the request. `home/kube.nix` puts `machine kube-credential` in front of it in `~/.kube/config`: it keeps the token in `$XDG_RUNTIME_DIR`, readable only by its owner, and asks for a new one a minute before it expires.

Recording failures are logged to `~/.local/state/machine/record.log`; `MACHINE_RECORD=0` skips recording for one command.

## Verifying artifacts

The host image is signed with the key in `image/files/etc/pki/containers/chelokot-machine.pub` (the private key exists only as the `SIGNING_SECRET` Actions secret). The image ships a `sigstoreSigned` policy for `ghcr.io/chelokot/machine`, so once a machine runs it, `ostree-image-signed:` updates are verified by rpm-ostree/bootc on every pull:

```sh
cosign verify --new-bundle-format=false --key image/files/etc/pki/containers/chelokot-machine.pub ghcr.io/chelokot/machine:nvidia
gh attestation verify oci://ghcr.io/chelokot/machine:nvidia --owner chelokot
```

The CLI and dev container images are signed keylessly through GitHub OIDC:

```sh
cosign verify ghcr.io/chelokot/dev:latest \
  --certificate-identity-regexp 'https://github.com/chelokot/dev/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```
