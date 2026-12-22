# Human To Do — Rustkins

Updated: 2026-12-22

## Pending

- [ ] Give Rustkins the etcd client settings from brain.
  - Why: jobs `Business.Truvis.co` and `Truvis.co` stop before deploy because `/etc/etcd/jenkins.env` is missing in the Rustkins container.
  - Source: `/etc/etcd/jenkins.env` on brain. That file is readable by the `jenkins` user.
  - Put a copy on zenbook at `/home/grimlock/Work/Rustkins/rustkins-data/etc-etcd/jenkins.env`.
  - Owner: `grimlock`. Mode: `600`.
  - Do not paste the values into chat or Git.
  - Rustkins mounts that directory at `/etc/etcd` read-only.
  - Done when: `docker exec rustkins test -r /etc/etcd/jenkins.env` exits 0.
  - Then rerun `Business.Truvis.co` and `Truvis.co` in Rustkins.

- [ ] Restore connectivity to `zero2wa` and `zero2wb` for `Go-Thing`.
  - Addresses: `192.168.71.1` and `192.168.71.2` (ZeroTier).
  - Problem: zenbook, brain, and the other tested hosts have no route to this network.
  - Done when: `ssh zero2wa` and `ssh zero2wb` work from the Rustkins container.
  - Also: the Rustkins `Go-Thing` pipeline has no Checkout stage, because the Jenkins job had no repository URL. Decide the repository URL for that job.
