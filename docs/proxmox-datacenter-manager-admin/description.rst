This tool exposes parts of Proxmox Datacenter Manager's administrative API on the local host.

In addition to ACME, certificate, support-status, system report, and package version
administration, it provides:

* **Tasks**: ``task list`` lists local host tasks, ``task log <upid> [--follow]`` prints a task's
  log without timestamps (and with ``--follow`` waits for a running task to finish and exits
  non-zero unless it finished with OK or warnings), and ``task stop <upid>`` stops a running task.
* **Node options**: ``node show`` prints the current host options from
  ``/etc/proxmox-datacenter-manager/node.cfg``, and ``node update [--delete <option>]`` changes or
  clears them.
* **Remotes**: ``remote update <id>`` accepts ``--disable <true|false>`` to disable or re-enable a
  remote, ``--folder <path>`` to file it in a folder, and ``--delete <property>`` (``web-url``,
  ``disable``, or ``folder``) to clear optional properties.
