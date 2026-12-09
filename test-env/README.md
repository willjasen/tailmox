# Deploying a Proxmox VM for Testing

### 📖 Overview 📖

To faciliate in quick testing, I have developed a way to create a testing environment such that multiple semi-preconfigured Proxmox hosts that are ready to test with can be setup easily by virtualizing Proxmox within Proxmox.

---

### ✏️ Preparation ✏️

The `create-vm-template.sh` script downloads the preconfigured image from an IPFS gateway, verifies it, and sets it up as a template named `tailmox-template` in Proxmox. It can also create linked clones of the template:

> **Important: current Tailmox test image source**
>
> The compressed image used by the default test template is permanently
> identified by this IPFS CID:
>
> ```text
> bafybeig3k2tpv33pcoveatirpbio4qgr7kltpnbau3ftlgpgi7emombzqy
> ```
>
> The uncompressed image CID is:
>
> ```text
> bafybeidxzo6vw73phymnsvqeb7ltulw3xj6yvrp4etd4vwcr7wweb6foya
> ```
>
> These values are also recorded in `template.json` and must not be changed
> for an existing image release. Record new CIDs as a new image release when
> publishing a replacement image.

```bash
./create-vm-template.sh \
  --vmid 50000 \
  --storage local-zfs \
  --bridge vlan3 \
  --clone-count 3 \
  --clone-vmid-start 50001
```

Run this command as root on a Proxmox node. If `--storage` is omitted, the script chooses the first enabled, active storage that supports VM images. It validates the selected storage and bridge before creating anything.

The standard test allocation is VM `50000` for `tailmox-template`. Linked
clone hostnames use the format `tailmox-t####`, where `####` is a random
four-character hexadecimal suffix.
The helper checks that every requested VM ID and name is available before it
creates the template or any clone.

From a local Tailmox checkout, set up the image on `pve-a2` with:

```bash
./tailmox vm-image
```

This connects with the local SSH key as `root`, copies only the image helpers to a temporary directory, runs the same checked template builder, and removes the temporary files afterward. Builder options pass through unchanged, for example `./tailmox vm-image --storage local-zfs --bridge vlan3 --clone-count 3`. Use `--host HOST` or set `TAILMOX_PVE_HOST` to target a different Proxmox host.

Use `--vmid 50000 --clone-vmid-start 50001` when a deployment requires an exact sequential template and clone ID range. The helper validates every requested ID before creating the template.

To create the linked clones remotely through the Proxmox API, first create the template on a Proxmox node, then run:

```bash
export PVE_API_TOKEN_ID='USER@REALM!TOKEN_ID'
export PVE_API_TOKEN_SECRET='TOKEN_SECRET'

./deploy-vms-api.sh \
  --api-url https://pve4.example.ts.net \
  --node pve4 \
  --template tailmox-template \
  --count 3 \
  --vmid-start 50001
```

The API helper prompts for any credentials that are not supplied through the environment. It creates stopped linked clones with random `tailmox-t####` hostnames by default. Every clone receives a `ready-for-testing` snapshot immediately after creation and before it can be started. Linked clones inherit the template storage. Use `--full --storage NAME` to place full clones on another storage, `--start` to start the clones after their snapshots exist, or `--bridge` to override the inherited template network.

The API helper defaults to clone IDs `50001` through `50003` when
`--count 3` is used. It checks all requested IDs and generated names before
creating any clone; use `--vmid-start` to choose a different contiguous range.
For multiple isolated test environments, allocate another contiguous range,
for example:

```bash
./deploy-vms-api.sh \
  --api-url https://pve4.example.ts.net \
  --node pve4 \
  --template tailmox-template \
  --count 3 \
  --vmid-start 50011
```

This creates VMs `50011`, `50012`, and `50013` with random `tailmox-t####`
hostnames. Always check the full requested ID and name range before
deployment; the helper refuses any collision.

Each linked clone receives a Proxmox note describing its VM ID, hostname,
source template, source image IPFS CID, Proxmox node, actual VirtIO bridge,
`/opt/tailmox` `dev` checkout, `dev-tailmox` service label, and
`ready-for-testing` recovery snapshot. The API helper uses the current
compressed CID by default; pass `--template-cid` when deploying a template
built from another image release.

To ensure that the linked clones can get online, review the network adapter settings within each VM. The network adapter uses `vlan3` by default, but your environment may be different.

The local template helper uses the `host` CPU type so nested virtualization is available and disables VM autostart by default. Use `--cpu TYPE` or `--onboot 1` to override those settings.

The default template resources are 2 vCPUs and 2048 MiB (2 GiB) of RAM;
linked clones inherit these settings.

Test VMs are configured with `serial0: socket` and `vga: std`, providing both
the graphical VGA display and `qm terminal <VMID>` serial access. The guest
image must also enable `serial-getty@ttyS0.service`; changing the Proxmox VM
settings alone does not create a serial login prompt.

The rapid testing workflow is split into three stages:

1. **Stage the template guest.** Run `stage-template.sh` inside a fresh nested
   Proxmox installation. It installs Tailscale and project dependencies,
   configures DHCP for both the guest IP and DNS, and enables the guest agent
   and serial console. It assigns a generated image hostname in the
   `tailmox-i####` format and prints it; record that exact hostname in the
   image identity log in `IMAGE-BUILD-NOTES.md`.
2. **Deploy the template.** Shut down the prepared guest, convert it to a
   template, then run `deploy-template.sh` on the outer Proxmox host. It uses
   the pinned IPFS image when a source image is needed and applies the
   `vlan3`, VGA, serial, guest-agent, resource, and note settings.
3. **Stage each linked clone.** After a clone boots, run `stage-clone.sh`
   inside it to set its DHCP identity, deploy the Tailmox checkout, and
   configure the development service label.

These scripts are test-environment tooling only; they are not part of the
Tailmox runtime installed on production Proxmox hosts.

### Fresh ISO installation workflow

The template workflow above is the fast path for deploying a known image. For
building a fresh image from scratch, use the separate
`install-proxmox-test-vm.sh` helper on the outer Proxmox node. It does not read
or modify `template.json`; its source manifest is `proxmox-iso.json`.

Before using it, fill in the official Proxmox ISO URL and SHA-256 in
`proxmox-iso.json`, or pass both values explicitly. The helper requires
`proxmox-auto-install-assistant` on the outer node and:

1. downloads and verifies the ISO over HTTPS;
2. prepares an unattended installer with DHCP networking and a root password;
3. embeds a first-boot hook that installs `qemu-guest-agent`, DHCP/DNS
   packages, the Tailmox development dependencies, and serial getty;
4. creates a new nested VM with `serial0: socket`, `vga: std`, `agent: 1`,
   `vlan3`, and a fresh installation disk; and
5. optionally starts the VM and waits for the guest agent.

The first-boot hook is intentionally small and leaves Tailmox authentication,
cluster membership, and template conversion to the existing staging workflow.
Cloud-init is not used: it cannot drive the Proxmox installer before the guest
boots, while the Proxmox unattended installer provides the required first-boot
hook directly.

Example:

```bash
./install-proxmox-test-vm.sh \
  --iso-url https://download.proxmox.com/iso/proxmox-ve_9.0-1.iso \
  --iso-sha256 SHA256 \
  --vmid 50051 \
  --storage local-zfs \
  --iso-storage local \
  --root-password-file /root/tailmox-test-password \
  --start \
  --wait-for-agent
```

After the guest agent is available, use `qm terminal 50051` once
`serial-getty@ttyS0.service` has started. Run `stage-template.sh` inside the
guest after validating the fresh installation, then shut it down and capture
the resulting image according to `IMAGE-BUILD-NOTES.md`.

When the guest is prepared and stopped, convert it into a template and create
the linked clones with the separate finalization helper:

```bash
./finalize-proxmox-test-template.sh \
  --vmid 50051 \
  --clone-count 3 \
  --clone-vmid-start 50052 \
  --iso-sha256 SHA256
```

The helper refuses to convert a running VM, preserves the serial/VGA and guest
agent settings already applied by the installer, adds a `ready-for-testing`
snapshot to every stopped linked clone, and records the ISO hash in the
template and clone notes. Before conversion it boots the guest, verifies a
reboot and `qm terminal` access, then uses that serial console to install or
update the required packages (`qemu-guest-agent`, `git`, `jq`, `expect`,
network/DNS dependencies, and Tailscale). Pass the same root-password file
used for ISO installation with `--root-password-file`. It does not start any
clone; use `stage-clone.sh` only after reviewing them.

**Boot-order requirement:** keep the installed disk first with
`boot: order=scsi0;ide2`. This prevents a completed ISO installation from
rebooting into the installer again; `ide2` remains attached only as the
fallback installer device until finalization removes it.

The installer answer file is supplied on a separate temporary FAT disk labeled
`proxmox-ais`, attached as `scsi1`. The prepared ISO uses
`--fetch-from partition --partition-label proxmox-ais` to find
`answer.toml`. The answer file downloads the branch-pinned
`test-env/prepare-proxmox-test-guest.sh` script from the `dev` branch on raw
GitHub after `network-online`, so package and service setup occurs from the
repository's shared deployment branch. The finalizer removes both `ide2` and `scsi1`
before converting the source VM into a template, so the answer disk and its
root-password hash are not inherited by clones.

To configure the outer Proxmox VM before starting a fresh guest, run:

```bash
./configure-proxmox-test-vm.sh --vmid 50051 --bridge vlan3 --start
```

It configures the VM's serial socket, VGA display, QEMU guest agent, and outer
network bridge. After logging into the nested guest, run the first workflow
stage as root:

```bash
./stage-template.sh
```

The underlying `prepare-proxmox-test-guest.sh` helper runs `apt-get update`,
installs or updates Tailscale, `qemu-guest-agent`, `git`, `jq`, and
`expect` plus `isc-dhcp-client` and `resolvconf`. It configures the nested
`vmbr0` bridge for DHCP, delegates `/etc/resolv.conf` to `resolvconf` so DNS
also comes from DHCP, then enables and starts `qemu-guest-agent.service`,
`serial-getty@ttyS0.service`, and `resolvconf.service`. Both helpers are
idempotent and stop before template conversion; run `qm template <VMID>` only
after verifying the guest.

Both deployment helpers add Proxmox Notes automatically. Imported templates are identified as stopped development sources, and linked clones record their source template and `ready-for-testing` recovery point.

Boot a new linked clone (the default credentials are `root` and
`tailmox-test`), copy `prepare-linked-clone.sh` into it, and run:

```bash
./prepare-linked-clone.sh --hostname tailmox-tabcd
reboot
```

The helper generates and reports a unique 16-character alphanumeric root
password for that clone. Pass `--root-password VALUE` to choose a 12–24
character alphanumeric password instead. Store reported passwords securely;
they are not written to the image, repository, or Proxmox notes.

The preparation helper converts the image's static `192.168.123.90` network
configuration to DHCP, installs the DHCP client and `resolvconf` when
necessary, delegates `/etc/resolv.conf` to the DHCP-managed resolver, removes
the stale image hostname from `/etc/hosts`, and deploys the latest `dev` branch
to `/opt/tailmox`. It also sets the shared Tailscale service label to
`dev-tailmox` and initializes `/usr/local/bin/tailmox`. It is safe to rerun on
an already-prepared clone, but refuses to update a dirty Git checkout or an
unrecognized network configuration. It does not authenticate Tailscale or
create or join a Proxmox cluster.

The guest bridge remains named `vmbr0` inside the nested Proxmox installation.
Its virtual NIC should be attached to the Proxmox host bridge `vlan3`.

The deployment helpers create the initial `ready-for-testing` snapshot automatically while each VM is stopped. This snapshot name is used by the `revert-test-vms.sh` script.

You are now ready to run/test the main script: `cd /opt/tailmox; git switch main; git pull --quiet; /opt/tailmox/tailmox.sh;`

Be sure to include the "--auth-key" parameter as well.

### Fresh ISO test VM conventions

These are the working conventions used for the fresh-ISO test VMs on the
`pve-a2`/`pve4` cluster (VMIDs `50060`+). Follow them for future test
deployments on any host in this cluster:

- **Naming:** name and hostname both use the `tailmox-i####` pattern (a
  4-character random hex suffix), matching the `stage-template.sh`
  generated-hostname convention above — even for a fresh-ISO VM created
  directly with `install-proxmox-test-vm.sh` rather than staged from a
  template. Generate the suffix with `openssl rand -hex 2`.
- **VMIDs are cluster-wide:** all hosts in this cluster (for example
  `pve-a2` and `pve4`) share the same Proxmox VMID namespace, so pick a
  distinct VMID per host even for otherwise-identical test VMs.
- **Always pass `--storage` explicitly.** `install-proxmox-test-vm.sh` falls
  back to "first active image storage" when `--storage` is omitted, which can
  silently land the disk on the wrong storage (for example a Ceph pool
  instead of `local-zfs`).
- **`proxmox-iso.json` may only contain placeholders** on a given host. Check
  it first; if empty, pass `--iso-url` and `--iso-sha256` explicitly using the
  official Proxmox ISO URL and its `SHA256SUMS` entry.
- **Redeploy fast:** when asked to redeploy, start the new VM's ISO
  download/install immediately and destroy the previous VM in parallel (or
  right beforehand), rather than waiting for teardown to finish first.
- **Boot order:** keep the installed disk first with
  `boot: order=scsi0;ide2` so a completed install does not reboot back into
  the installer (see the boot-order requirement above).
- **Root password retrieval:** each host keeps its VM root password at
  `/tmp/tailmox-root-password` (created with
  `openssl rand -base64 18 > /tmp/tailmox-root-password && chmod 600 /tmp/tailmox-root-password`
  if it doesn't already exist); read it with
  `ssh root@<host> 'cat /tmp/tailmox-root-password'`.
- **Enterprise apt repos:** `prepare-proxmox-test-guest.sh` disables every
  `*.list`/`*.sources` file under `/etc/apt/sources.list.d` that references
  `enterprise.proxmox.com` (not just fixed filenames like
  `pve-enterprise.sources`, since Proxmox 9 ships the enterprise Ceph repo
  under its own `ceph.sources`). DEB822 `.sources` files use a boolean
  `Enabled: true/false` key (not the legacy `.list` `yes`/`no`), and the key
  may be entirely absent (which defaults to enabled) — the helper sets or
  appends `Enabled: false` accordingly instead of only rewriting an existing
  `yes` value.

---

### 🤓 The Scripts 🤓

`test-env/stage-template.sh` - prepares a fresh nested Proxmox guest for image capture

`test-env/deploy-template.sh` - downloads the pinned IPFS image when needed and creates the Proxmox template

`test-env/stage-clone.sh` - prepares a booted linked clone for Tailmox testing

`test-env/create-vm-template.sh` - implementation used by `deploy-template.sh`; creates a VM template and can create local linked clones

`test-env/setup-vm-image.sh` - stages and runs the template builder on `pve-a2` (or another selected Proxmox host) from a local checkout

`test-env/prepare-linked-clone.sh` - prepares a newly booted clone with DHCP, a unique hostname, and the latest Tailmox development branch

`test-env/prepare-linked-clone-agent.sh` - applies the same DHCP, hostname,
and branch preparation through the Proxmox guest agent when a clone still has
the image's static `192.168.123.90` address and cannot yet be reached by SSH.
For VM-ID-based environments, run it on the Proxmox host with
`--vmid 50011`; it defaults the guest hostname to a random `tailmox-t####` name.

`test-env/IMAGE-BUILD-NOTES.md` - records the next-image checklist and the image/preparation-helper versioning contract

`test-env/download-template.sh` - used to download the disk image of a previously configured Proxmox host that is ready for testing with Tailmox

`test-env/deploy-vms-api.sh` - creates linked clones of an existing template through the Proxmox API

`test-env/revert-test-vms.sh <VM_ID> [VM_ID ...]` reverts test VMs to the
`ready-for-testing` snapshot. Pass `--delete-tailscale-devices` to also delete
all devices tagged `tag:tailmox` from the tailnet before restarting the VMs.
This option requires an interactive terminal and prompts for the Tailscale API
key with input hidden; credentials cannot be supplied on the command line.

I currently have three Proxmox VMs with Proxmox installed inside of each. I am able to revert each VM to a snapshot named "ready-for-testing" that was taken after dependencies are installed and the "tailmox" project was cloned into the VM, but right before the script has been run for the first time. This allows testing `tailmox.sh` easily by reverting the VMs before the clustering processes and data have been created.

---

<img width="500" height="323" alt="yo dawg" src="https://github.com/user-attachments/assets/e3e3086b-7d70-4b73-8c31-ac40a33484d1" />
