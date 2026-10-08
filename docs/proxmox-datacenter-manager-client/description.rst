This tool implements a datacenter manager client, i.e. it can connect to any datacenter manager with
the same major version and issue management commands, query status and control remotes and their
resources.

Commands that start a task on a Proxmox VE remote, for example ``pve qemu start``, wait for the task
to end, as do ``updates refresh`` and ``subscriptions apply-pending`` for the task they start on the
Proxmox Datacenter Manager host. They exit with an error if the task failed, while a task that
finished with warnings counts as success. The ``task log`` commands with the ``--follow`` option
wait for a running task to end and set the exit status the same way.
