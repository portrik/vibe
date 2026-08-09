# Viber

Viber provides isolated Linux environments for working on host projects.

## Language

**Project**:
A host directory selected as an isolated workspace. Moving or renaming its directory does not change its identity.
_Avoid_: Working directory, repository

**Project ID**:
A stable, non-secret identifier assigned by Viber to a Project.
_Avoid_: Project path, disk ID

**Project VM**:
A running sandboxed Linux environment associated with one Project. Its lifetime is independent of any individual Connection.
_Avoid_: Session, shell

**Maintenance VM**:
A transient local Linux environment that installs or repairs the Guest Launcher on an offline disk. It is never a Project VM.
_Avoid_: Project VM, migration VM

**Guest Launcher**:
The minimal, stable boot integration persisted in a guest disk. It runs the current host-supplied Viber entrypoint from a read-only share.
_Avoid_: Guest agent, setup script

**Connection**:
An authenticated SSH attachment to a Project VM made with a standard SSH client. It may be interactive or noninteractive, and closing it does not stop the Project VM.
_Avoid_: VM, instance

**Active Configuration**:
The resolved settings with which a Project VM is currently running. It remains fixed until the Project VM stops.
_Avoid_: Requested configuration, saved flags

**SSH Target**:
The trusted, host-only OpenSSH configuration used by standard clients to create a Connection to a Project VM.
_Avoid_: Project-local SSH config, Viber shell, connection command
