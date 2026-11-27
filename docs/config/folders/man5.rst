===========
folders.cfg
===========

Description
===========

The file ``/etc/proxmox-datacenter-manager/folders.cfg`` is a configuration
file for Proxmox Datacenter Manager. It contains the folders that group
remotes. Each ``folder: <path>`` section defines a folder. The path consists of
up to three names of up to 64 characters each, joined by ``/``, for example
``vienna/test``, and is up to 120 characters long. The folder is nested in the
folder whose path is the same without the last name, which must exist too. The
``folder`` property of a remote in ``remotes.cfg`` refers to the path of one of
these folders. If the file does not exist, no folders are configured.

Options
=======

.. include:: config.rst

.. include:: ../../pdm-copyright.rst
