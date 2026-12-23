# Admit commands by Execution Pod capacity

[ADR 0210](0210-task-layer-storage-grows-with-use.md) adds storage checks for new writes and keeps inspection and cleanup available during a capacity wait.

Decided on 2026-11-30 for #1184 and related issues.

Command Admission counts foreground commands and Python cells per allocation. The cap is the smaller of two per CPU and one per 512 MiB. Both memory and thread use must be below 80% of their ceilings. Background processes and previews contribute to measured use. The Pod publishes use once per second. Queueing releases worker and database capacity. Report queue delay separately from execution time.

Allocate 90% of min(threads-max, pid_max) in proportion to the Pod memory share of node allocatable memory. Reserve 64 host tasks for the supervisor and allow one guest thread for every three remaining host tasks, rounding down. Keep the 64 MiB minimum Pod size. All guest commands retain UID 0 to install packages under ADR 0111. Drop CAP_SETUID, CAP_SETGID and CAP_SYS_RESOURCE and protect the guest process ceiling. Configure apt to use root as its sandbox user. Commands such as su and sudo cannot switch identities. A fixed kubelet ceiling of 1024 would override this allocation. Per-command memory isolation belongs to #1233 and #1240.

The guest thread guarantee applies to normal mode. Docker mode retains CAP_SYS_ADMIN for the inner daemon. Operators must opt in, schedule Docker Pods on Tenant-dedicated nodes and enable the node guard. The Runner refuses Docker admission without a verified task ceiling on the Sentry cgroup.

On 2026-12-02 an isolated arm64 kind cluster running gVisor systrap admitted a 256 MiB Debian test Pod. With Sentry pids.max set to 512, UID 0 and the normal capability reductions, apt installed and ran GNU hello 2.10-5. Changing UID and raising RLIMIT_NPROC failed. With a seccomp filter protecting a ceiling of 128, both lowering it to 127 and raising it to 129 failed, and apt reinstalled hello. This measured the normal guest profile on Debian trixie. Production-image and 28-Run acceptance are separate checks.
