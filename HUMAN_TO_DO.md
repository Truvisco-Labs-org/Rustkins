# Human To Do — Rustkins

Master checklist: [HUMAN_TO_DO.md](../HUMAN_TO_DO.md)

Updated: 2026-12-22

## Pending

- [ ] Add missing credentials for imported Jenkins jobs in Rustkins.
  - `Flutter-Base-App` (19 secret text credentials):
    - `prod-backend-url-flutter-base-app`
    - `prod-cookie-domain-flutter-base-app`
    - `prod-database-url-flutter-base-app`
    - `prod-frontend-url-flutter-base-app`
    - `prod-google-client-id-flutter-base-app`
    - `prod-google-client-secret-flutter-base-app`
    - `prod-llm-api-key-flutter-base-app`
    - `prod-nvidia-api-key-flutter-base-app`
    - `prod-openai-api-key-flutter-base-app`
    - `prod-openai-base-url-flutter-base-app`
    - `prod-smtp-from-flutter-base-app`
    - `prod-smtp-host-flutter-base-app`
    - `prod-smtp-pass-flutter-base-app`
    - `prod-smtp-port-flutter-base-app`
    - `prod-smtp-user-flutter-base-app`
    - `prod-supabase-anon-key-flutter-base-app`
    - `prod-supabase-jwt-secret-flutter-base-app`
    - `prod-supabase-service-role-key-flutter-base-app`
    - `prod-supabase-url-flutter-base-app`
  - `FamilyNet.space`: secret text `familynet-cloudflare-tunnel-id`.
  - `Automated-Storyboard` and `Automated-Storyboard-single`: secret file `frameline-env-file` (or set the job parameter to an existing credential id).
  - `TaskNinja.Work`: secret files `taskninja-production-deploy-env`, `taskninja-production-web-env`, `taskninja-staging-deploy-env`, `taskninja-staging-web-env`.
  - Why: Rustkins credential scan reports these as missing. The Rustkins jobs stop at the credential lookup.
  - Done when: reruns of these jobs no longer stop with `credential '<name>' not found`.

- [ ] Grant the Rustkins/Jenkins agent SSH access to the FamilyNet app server for Ansible.
  - `FamilyNet.space` #2 fails at Ansible for `grimlock@150.136.217.87`: `Permission denied (publickey)`.
  - Install an authorized private key for `grimlock` on the agent, or add a Jenkins SSH credential and use `sshagent(...)` in the FamilyNet Jenkinsfile.
  - Done when: Ansible deploy and verify stages connect and pass.

- [ ] Renew the shared `cloudflare-api-token` credential in Rustkins and Jenkins.
  - The Cloudflare token verify API returns HTTP 401 for the current value.
  - The same shared credential is used by multiple Cloudflare deploy, DNS, and certificate jobs.
  - Done when: Cloudflare token verification succeeds and those jobs authenticate.

- [ ] Restore or retire the SitesOnPurpose Cloudflare Pages target.
  - Rustkins build `SitesOnPurpose-Build` #2 fails at Deploy Frontend: Cloudflare returns "Project not found" for Pages project `sitesonpurpose-frontend`.
  - See `SitesOnPurpose/HUMAN_TO_DO.md` in the repo.
  - Done when: the Pages project and DNS exist in the configured account, or the job and account credentials are updated.

## Fixed

- The Rustkins container now has `ansible`, `ansible-playbook`, `python`, Playwright Chromium runtime libraries, and the Docker `buildx` plugin; the Dockerfile installs them.
- The importer now handles static env values in double-quoted shell steps, helper function env arguments, map `.get(..., default)`, and Linux-only iOS conditions.
- Updated stored jobs from the latest Jenkinsfiles, removing stale `test-database-url-shipwright` and `web1-ssh` requirements.
