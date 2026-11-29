# What belongs in the Datacenter Manager

These are guidelines, not hard rules. For an exception, explain in the commit message why a link to
the remote's web interface is not enough.

## Purpose

Proxmox Datacenter Manager (PDM) is a datacenter manager, not just a dashboard or a remote control
for single settings. Its strength is having information from many remotes and products in one
place. It should combine that information to build features that no single Proxmox VE or Proxmox
Backup Server can offer without the full view.

Showing remote information or settings one to one is fine where it falls out cheaply, for example a
status the overview already loads. But it is a side effect at most, almost never the sole goal of a
feature.

PDM also does not try to mirror the thousands of options of Proxmox VE or Proxmox Backup Server in
its API, CLI or web interface. Each mirrored option must stay correct across all supported remote
versions, and mirroring them pulls the products' complexity into PDM.

## Improve the product first

When a remote lacks a feature, or only offers it slowly or awkwardly, improve the product itself
first. Add or extend its API, or fix the slow path at the source, instead of adding workarounds or
extra polling in PDM. Everyone using the product benefits, and PDM does not carry workaround code.
The PDM feature can simply require the product version with the change.

## What fits

1. **Features built on the combined view.** Capabilities no single remote can provide on its own:
   search and comparison across remotes, guest migration between remotes, central update and
   subscription management, views spanning remotes and products, SDN zones across clusters, or
   managing a Ceph cluster shared by several remotes. This is where PDM should grow most.
2. **Overview and insight.** State, health, usage and trends that administrators compare across
   remotes, or that help them understand a problem they found in PDM.
3. **Daily operations on existing objects.** Acting on what PDM shows: power actions, migration,
   snapshots, updates, notes, tags and routine sizing such as CPU and memory, especially in bulk or
   across remotes.

**Out of scope by default:** how things are built stays in the product. This covers the hardware
layout of a guest (disks, network devices, passthrough), creating guests, storage, node networking,
cluster and Ceph setup, and root-only settings. PDM links to the matching place in the remote's
web interface.

**Exceptions for convenience:** an action outside this scope can still fit if it finishes a
frequent or urgent task right where the administrator already is. Expose only that action, not the
editor around it. For example, growing a guest disk that is running out of space could make sense;
a hardware editor or creating guests does not.

## Checks before adding it

Once a feature fits, check that PDM can deliver it safely:

- **Versions.** Know what a change does on every supported remote version. If an older remote
  rejects an unknown endpoint or parameter without changing anything, PDM can report the required
  version, or hide the feature when it knows the remote is too old. If two versions accept the same
  input but act differently, check the remote's version or capabilities first, or link to the
  remote instead.
- **No copied state.** PDM reads remote configuration from the remote and changes it through its
  API. Cached data is for display and must not become a second source of truth.
- **Permissions.** PDM checks the caller's privileges on every affected object, because the
  remote only sees PDM's API token. Privileges do not have to map one to one. But a privilege on a
  narrow scope, like one guest, must never allow wider changes on the remote. Keep the rule simple
  enough to explain in one sentence.
- **Outcome.** Record who started a change and what happened, for example in a task log. For work
  on several targets, show which ones completed, failed or have no confirmed result.
- **Upkeep.** Reuse the shared crates and widgets (pve-api-types, pbs-api-types, proxmox-yew-comp)
  and the terms of the remote. If keeping a second editor correct across versions costs more than
  the shortcut saves, link instead.

## When in doubt

Link to the remote's web interface. Adding a feature later is easier than removing one.
