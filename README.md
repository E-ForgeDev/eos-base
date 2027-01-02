<p align="center"><img src=".github/readme/banner.svg" alt="eos-base: Drivers and system services of E-OS" width="100%"></p>

![fork of: redox-os/base](.github/readme/fork.svg) ![license: MIT](.github/readme/license.svg) ![branch: eos-july](.github/readme/branch.svg)

[**E-OS**](https://gitlab.com/E-ForgeDev/e-os) · [**Upstream**](https://gitlab.redox-os.org/redox-os/base) · [**Polski**](README.pl.md)

Everything that runs between the kernel and the first program: `init`, the drivers, the network stack, terminals, logs and RAID-1.

## Place in the system

```text
eos-bootloader → eos-kernel → eos-base → eos-orbital → eos-orbutils
```

## What we changed and why

| Area | Change | Why |
|---|---|---|
| USB | Hubs work, and writes to USB disks are complete and durable | A keyboard behind a hub and a pendrive can be relied on |
| Network | `igcd`, a driver for Intel I225, I226 and igb cards | Wired network on newer boards |
| Disks | A filesystem can flush the write cache of the disk; damaged partition tables and unusual block sizes are refused with a reason | Saved files survive a power cut, and a bad disk does not stop the system |
| Keyboard | The Polish layout with the right Alt | ą, ę, ł and the rest can be typed |
| Rights | The process manager checks each request, and the RAM filesystem respects owners | One user cannot change the processes or files of another |
| RAID-1 | The size of an array comes from its disks, not from its label | A wrong label cannot cause a write past the end |

These are the main ones. Everything we added is in the [history of `eos-july`](https://gitlab.com/E-ForgeDev/eos-base/-/commits/eos-july).

## Build

The main repository builds it as part of the system, from [`recipes/core/base/recipe.toml`](https://gitlab.com/E-ForgeDev/e-os/-/blob/main/recipes/core/base/recipe.toml):

```sh
git clone https://gitlab.com/E-ForgeDev/e-os.git && cd e-os
bash scripts/eos-build.sh x86_64
```

## Check

```sh
./check.sh           # build for x86_64
./check.sh --all     # every architecture
./check.sh --test    # start the base system
```

## More

[Technical details](docs/details.md)

---

[Report a vulnerability](https://gitlab.com/E-ForgeDev/e-os/-/blob/main/SECURITY.md) · MIT, as upstream · Developed on GitLab, copied to GitHub
