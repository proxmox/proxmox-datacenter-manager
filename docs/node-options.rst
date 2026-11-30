.. _node_options:

Node Options
------------

Some options of the Proxmox Datacenter Manager host are stored in
``/etc/proxmox-datacenter-manager/node.cfg``. You can change them in the web interface under
"Configuration > Options", which requires the ``System.Modify`` privilege on ``/system``, or with
``proxmox-datacenter-manager-admin node update``. An option that is not set uses its default. To
return to the default, clear the field in the web interface, or pass the option name to
``--delete`` on the command line, for example:

.. code-block:: console

  # proxmox-datacenter-manager-admin node update --metric-collection-interval 300
  # proxmox-datacenter-manager-admin node update --delete metric-collection-interval

The running services pick up a change without a restart, at the time noted for each option. If
the file cannot be read, for example because of an invalid value, no remote task history and no
task archives are removed until it can be read again.

``http-proxy``
  The HTTP proxy for APT, in the format ``[http://]<host>[:port]``, see
  :ref:`node_options_http_proxy`. It is written to the APT configuration when it is saved.

``metric-collection-interval``
  The interval in seconds at which metrics are collected from the remotes, from 60 to 900. The
  default is 600 seconds. A shorter interval keeps graphs and leaderboards more current, at the
  cost of more requests to the remotes. A collection run waits for all remotes, so slow or
  unreachable remotes can delay the next runs, especially with a short interval. The remotes keep
  about 30 minutes of metrics. The maximum leaves room for one missed scheduled collection, but
  longer delays can still leave gaps. The web interface and admin CLI notify the collector to
  reschedule the next collection without interrupting one already in progress. If notification
  fails or you edit ``node.cfg`` directly, the collector reads the change at the next scheduled
  collection.

``remote-task-max-days``
  The number of days for which the history of remote tasks is kept, from 2 to 365. The default is
  7 days. The history is stored in one archive file per day, starting at 00:00 UTC, and the
  current day counts as the first one. So a value of 7 keeps the tasks of the current day and of
  the 6 days before it. A change takes effect within an hour, at the next maintenance of the task
  archive. Lowering the value permanently removes the older tasks then. Raising it keeps the
  existing history longer, but does not bring back tasks that were already removed. A longer
  history needs more disk space and makes queries over the whole history slower.

``task-log-max-days``
  The retention period in days for the task archive of the Proxmox Datacenter Manager host. The
  cleanup removes whole archive files, so individual task logs can be kept longer, especially on
  hosts with few tasks. By default, retention is limited by the number of archive files rather than
  their age. Setting this option replaces that file-count limit. The policy is applied at the daily
  log rotation at midnight, and lowering the value permanently removes the older archives then.
