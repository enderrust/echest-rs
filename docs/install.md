# Installing Echest

## With the script

```sh
./scripts/install.sh
```

This builds a release binary, installs it to `~/.cargo/bin`, installs the
service to `~/.config/systemd/user/`, then enables and restarts it. To update,
run `git pull` and then the script again.

If a new version changes the database format, the script converts your
recordings once. An interrupted conversion leaves them as they were. Older
versions of Echest can't read the new format.

The service starts when you log in. To start it at boot and keep it running
after you log out, enable lingering once:

```sh
loginctl enable-linger "$USER"
```

## Without the service

```sh
cargo build --release --locked
./target/release/echest record
```

This records until Ctrl-C. Running `echest` with no command does the same.

## Setting up the service by hand

```sh
cargo install --locked --path .
mkdir -p ~/.config/systemd/user ~/.local/share/echest
chmod 700 ~/.local/share/echest
cp contrib/echest.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable echest
systemctl --user restart echest
```

If the binary is not in `~/.cargo/bin`, change `ExecStart` in the installed
service file to the path printed by `command -v echest`.

## Storage

The service keeps up to 20 past sessions, starts a new one every 24 hours or
128 MB, and deletes the oldest once the database passes 512 MB. To change this,
or to add `--no-journal`, edit the flags on `ExecStart` in the installed service
file. The install script overwrites that file, so reapply your changes after
updating.

`echest prune` cannot run while the recorder does. Stop it first:

```sh
systemctl --user stop echest
echest prune --keep-sessions 5
systemctl --user start echest
```

## Building a tarball

`./scripts/package.sh` writes `dist/echest-<version>-<arch>-linux.tar.gz` and a
`.sha256` file. To install from one, run this in the folder holding both:

```sh
sha256sum -c echest-*.tar.gz.sha256
tar xzf echest-*.tar.gz
cd echest-*/
install -Dm755 echest ~/.cargo/bin/echest
mkdir -p ~/.config/systemd/user ~/.local/share/echest
chmod 700 ~/.local/share/echest
cp contrib/echest.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now echest
```

## Uninstalling

```sh
systemctl --user disable --now echest
rm ~/.config/systemd/user/echest.service ~/.cargo/bin/echest
systemctl --user daemon-reload
```

Your recordings stay in `~/.local/share/echest`. Delete that folder to remove
them too.
