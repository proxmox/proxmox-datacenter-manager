
.. _auth_and_access:

Authentication & Access Control
===============================

.. _users:

User Configuration
------------------

Proxmox Datacenter Manager supports several authentication realms, and you need to choose the realm when
you add a new user. Possible realms are:

:pam: Linux PAM standard authentication. Use this if you want to authenticate as a Linux system
      user. The users needs to already exist on the host system.

:pdm: Proxmox Datacenter Manager realm. This type stores hashed passwords in
      ``/etc/proxmox-datacenter-manager/access/shadow.json``.

:openid: OpenID Connect server. Users can authenticate against an external OpenID Connect server.

:ldap: LDAP server. Users can authenticate against external LDAP servers.

:ad: Active Directory server. Users can authenticate against external Active Directory servers.

The `root@pam` superuser has full administration rights on everything, so it's recommended to add
other users with less privileges.

.. _api_tokens:

API Tokens
----------

Any authenticated user can generate API tokens, which can in turn be used to configure various
clients, instead of directly providing the username and password.

API tokens serve two purposes:

#. Easy revocation in case client gets compromised
#. Limit permissions for each client/token within the users' permission

An API token consists of two parts: an identifier consisting of the user name, the realm and a
tokenname (``user@realm!tokenname``), and a secret value. Both need to be provided to the client in
place of the user ID (``user@realm``) and the user password, respectively.

The API token is passed from the client to the server by setting the ``Authorization`` HTTP header
with method ``PDMAPIToken`` to the value ``TOKENID:TOKENSECRET``.

.. _access_control:

Access Control
--------------

By default, new users and API tokens do not have any permissions. Instead you need to specify what
is allowed and what is not.

Proxmox Datacenter Manager uses a role- and path-based permission management system.  An entry in
the permissions table allows a user, group or token to take on a specific role when accessing an
'object' or 'path'. This means that such an access rule can be represented as a triple of '(path,
user, role)', '(path, group, role)' or '(path, token, role)', with the role containing a set of
allowed actions, and the path representing the target of these actions.

.. _acl_privs:

Privileges
~~~~~~~~~~

Privileges are the building blocks of access roles. They are internally used to enforce the actual
permission checks in the API.

**System.Audit**
  Allows knowing about the system and its status.

**System.Modify**
  Allows modifying system-level configuration, or cluster-wide Ceph settings on
  hyper-converged Proxmox VE remotes.

**Sys.Console**
  Allows access to the Proxmox Datacenter Manager host console (on ``/system``) as well as remote
  Proxmox VE node and guest consoles and the Proxmox Backup Server shell.

**Sys.PowerManagement**
  Allows powering off or rebooting the system, or the nodes of remotes.

**Resource.Audit**
  Allows auditing guests, storages, datastores, Ceph clusters, cached update summaries, and other
  resources, as well as probing remote TLS certificates. On ``/resource/{id}/guest/{vmid}``, it
  also allows listing and following that guest's power, migration, configuration, and snapshot
  tasks.

**Resource.PowerManagement**
  Allows starting, shutting down, rebooting and stopping guests. Bulk start and shutdown require
  this privilege on every selected guest.

**Resource.Manage**
  Allows resetting, pausing, hibernating and resuming virtual machines, managing guest snapshots
  on ``/resource/{id}/guest/{vmid}``, and stopping remote tasks on ``/resource/{id}``.

**Resource.Modify**
  Allows modifying resources, like making configuration changes.

**Resource.Create**
  Allows creating a guest.

**Resource.Delete**
  Allows deleting a guest.

**Resource.Migrate**
  Allows remote migration of a guest.

**Access.Audit**
  Allows auditing permissions and users.

**Access.Modify**
  Allows modifying permissions and users.

**Realm.Allocate**
  Allows viewing, creating, modifying and deleting realms

.. _acl_roles:

Access Roles
~~~~~~~~~~~~

An access role combines one or more privileges into something that can be assigned to a user or API
token on an object path.

Currently, there are only built-in roles, meaning you cannot create your own, custom role.

The following roles exist:

**NoAccess**
  Disable Access - nothing is allowed.

**Administrator**
  Can do anything, on the object path assigned.

**Auditor**
  Can view the status and configuration of things, but is not allowed to change
  settings.

**ResourceAuditor**
  Can inspect resources without system or access control audit rights.

**ResourceOperator**
  Can inspect resources and start, shut down, reboot or stop guests. Does not grant console access.


.. _acl_object_paths:

Objects and Paths
~~~~~~~~~~~~~~~~~

Access permissions are assigned to objects, such as remotes, nodes, guests, datastores, views, or
system resources.

We use filesystem-like paths to address these objects. These paths form a natural tree, and
permissions of higher levels (shorter paths) can optionally be propagated down within this
hierarchy.

Paths can be templated, meaning they can refer to the actual id of a configuration entry. When an
API call requires permissions on a templated path, the path may contain references to parameters of
the API call. These references are specified in curly brackets.

Some examples are:

.. table::
  :align: left

  ====================================== ==========================================================
  ``/resource``                          Access to *all* resources managed by Proxmox Datacenter
                                         Manager.
  ``/folder/{path}``                     Access to a remote folder and, with propagation, to its
                                         subfolders and all remotes filed below it.
  ``/resource/{id}``                     Access to resources on a specific remote.
  ``/resource/{id}/datastore``           Access to *all* datastores on a specific Proxmox Backup
                                         Server remote.
  ``/resource/{id}/datastore/{name}``    Access to a specific datastore on a Proxmox Backup Server
                                         remote.
  ``/resource/{id}/guest``               Access to *all* virtual guests on a specific remote.
  ``/resource/{id}/guest/{vmid}``        Access to a specific virtual guest on a specific remote.
  ``/resource/{id}/storage``             Access to *all* storages on a specific Proxmox VE remote.
  ``/resource/{id}/storage/{name}``      Access to a specific storage on a Proxmox VE remote.
  ``/resource/{id}/node``                Access to *all* nodes on a specific remote.
  ``/resource/{id}/node/{name}``         Access to a specific node on a specific remote.
  ``/resource/{id}/node/{name}/system``  Access to node system operations (such as updates) on a
                                         remote node.
  ``/view``                              Access to views.
  ``/view/{id}``                         Access to a specific view.
  ``/system``                            Access to host administration and shell.
  ``/system/auto-installation``          Access to automated installation management.
  ``/system/certificates``               Access to host TLS and ACME certificate management.
  ``/system/log``                        Access to host system and API access logs.
  ``/system/network``                    Access to host network settings (including
                                         ``/system/network/dns`` and
                                         ``/system/network/interfaces[/{iface}]``).
  ``/system/notes``                      Access to shared datacenter notes.
  ``/system/status``                     Access to host node status metrics.
  ``/system/tasks``                      Access to host task history and logs.
  ``/system/time``                       Access to host time and timezone settings.
  ``/access``                            Access to access control configuration.
  ``/access/acl``                        Access to view or manage ACL permissions.
  ``/access/users``                      User administration.
  ``/access/domains``                    Administrative access to authentication realms.
  ====================================== ==========================================================

Inheritance
^^^^^^^^^^^

As mentioned earlier, object paths form a file system like tree, and permissions can be inherited by
objects down that tree through the propagate flag, which is set by default. We use the following
inheritance rules:

* Permissions for API tokens are always limited to those of the user.
* Permissions on deeper, more specific levels replace those inherited from an upper level.

.. _acl_delegate_site:

Delegating a Site
^^^^^^^^^^^^^^^^^

Permissions on a :ref:`remote folder <remote_folders>` apply to the remotes filed in it and in its
subfolders. This lets you delegate a site without granting access to other remotes.

For example, to let the user ``ops@pdm`` inspect the guests of the Vienna site and start, shut
down, reboot, or stop them:

#. File the remotes of the site in a folder, for example ``vienna``.
#. In **Configuration -> Access Control -> Permissions**, select **Add**, then **User Permission**.
#. Enter ``/folder/vienna`` as **Path**, select ``ops@pdm`` as **User** and ``ResourceOperator``
   as **Role**, and keep **Propagate** checked.

On the command line, the same entry is added with::

    proxmox-datacenter-manager-client acl update /folder/vienna ResourceOperator --auth-id ops@pdm

Use ``ResourceAuditor`` for read-only access. The path consists of ``/folder/`` and the path of the
folder, for example ``/folder/vienna/test`` for the subfolder ``test`` of ``vienna``. ``/folder``
alone is not a valid path, and an entry can only be added for an existing folder. Any role can be
assigned on a folder, but its privileges apply only to the folder and the remotes below it. For
example, ``Administrator`` on ``/folder/vienna`` allows changing the configuration of the remotes
in Vienna, but not permissions or folders, which require ``Access.Modify`` on ``/access/acl``.

For a resource of a filed remote, Proxmox Datacenter Manager considers the entries on ``/`` and
``/resource``, then those on the folders of the remote from the outermost to the innermost, for
example ``/folder/vienna`` and ``/folder/vienna/test``, then those on the remote and the path of
the resource below it. An entry on a more specific level replaces the roles inherited from above;
it does not add to them. For example:

* ``ResourceAuditor`` for ``ops@pdm`` on ``/resource/cluster-a/guest/100``, a guest in Vienna,
  lets this user inspect that guest, but no longer start or stop it.
* A propagating ``NoAccess`` entry for a user on ``/folder/vienna/prod`` removes the access that
  this user inherits from ``/``, ``/resource``, or ``/folder/vienna`` on all remotes in
  ``vienna/prod``, unless a more specific entry grants it again. The remotes in ``vienna/test`` are
  not affected.

Folder pages and their notes require ``Resource.Audit`` on the folder or ``Access.Modify`` on
``/access/acl``. Entries on ``/``, ``/resource``, and parent folders propagate to a folder:
``Resource.Audit`` on ``/resource`` grants access to all folder pages, and a propagating
``NoAccess`` entry on ``/resource`` hides them unless an entry on the folder or a parent folder
grants access again. An entry without propagation applies to the folder only, not to the remotes
and folders below it, so ``Resource.Audit`` on a parent folder without propagation only lists and
opens that folder, including its comment and notes. Filing, moving, and unfiling remotes changes
which folder entries apply to them, see :ref:`remote_folders`.


Configuration & Management
~~~~~~~~~~~~~~~~~~~~~~~~~~

Access permission information is stored in ``/etc/proxmox-datacenter-manager/access/acl.cfg``.
The file contains 5 fields, separated using a colon (':') as a delimiter. A typical entry takes the
form:

``acl:1:/resource:john@pdm:Administrator``

The data represented in each field is as follows:

#. ``acl`` identifier
#. A ``1`` or ``0``, representing whether propagation is enabled or disabled, respectively
#. The object on which the permission is set. This can be a specific object (like a single view) or
   a top level object, which with propagation enabled, represents all children of the object also.
#. The user(s)/token(s) for which the permission is set
#. The role being set

You can manage permissions via **Configuration -> Access Control -> Permissions** in the web
interface.

API Token Permissions
~~~~~~~~~~~~~~~~~~~~~

API token permissions are calculated based on ACLs containing their ID, independently of those of
their corresponding user. The resulting permission set on a given path is then intersected with that
of the corresponding user.

In practice this means:

#. API tokens require their own ACL entries
#. API tokens can never do more than their corresponding user

Two-Factor Authentication
-------------------------

Introduction
~~~~~~~~~~~~

With simple authentication, only a password (single factor) is required to successfully claim an
identity (authenticate), for example, to be able to log in as `root@pam` on a specific instance of
Proxmox Datacenter Manager. In this case, if the password gets leaked or stolen, anybody can use it
to log in - even if they should not be allowed to do so.

With two-factor authentication (TFA), a user is asked for an additional factor to verify their
authenticity. Rather than relying on something only the user knows (a password), this extra factor
requires something only the user has, for example, a piece of hardware (security key) or a secret
saved on the user's smartphone. This prevents a remote user from gaining unauthorized access to an
account, as even if they have the password, they will not have access to the physical object (second
factor).

Available Second Factors
~~~~~~~~~~~~~~~~~~~~~~~~

You can set up multiple second factors, in order to avoid a situation in which losing your
smartphone or security key locks you out of your account permanently.

Proxmox Datacenter Manager supports three different two-factor authentication methods:

* TOTP (`Time-based One-Time Password <https://en.wikipedia.org/wiki/Time-based_One-Time_Password>`_).
  A short code derived from a shared secret and the current time, it changes
  every 30 seconds.

* WebAuthn (`Web Authentication <https://en.wikipedia.org/wiki/WebAuthn>`_).  A general standard for
  authentication. It is implemented by various security devices, like hardware keys or trusted
  platform modules (TPM) from a computer or smart phone.

* Single use Recovery Keys. A list of keys which should either be printed out and locked in a secure
  place or saved digitally in an electronic vault.  Each key can be used only once. These are
  perfect for ensuring that you are not locked out, even if all of your other second factors are
  lost or corrupt.

.. todo expand this section and chapter more (see pbs)

