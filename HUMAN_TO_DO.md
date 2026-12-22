# Human To Do — Rustkins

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
  - `Shipwright-Crew-Orchestrator`: secret text `test-database-url-shipwright`.
  - `FamilyNet.space`: secret text `familynet-cloudflare-tunnel-id`.
  - `Automated-Storyboard` and `Automated-Storyboard-single`: secret file `frameline-env-file` (or set the job parameter to an existing credential id).
  - `Zombie-Tombs`: SSH username/key credential `web1-ssh`, and select it in the job parameter.
  - `TaskNinja.Work`: secret files `taskninja-production-deploy-env`, `taskninja-production-web-env`, `taskninja-staging-deploy-env`, `taskninja-staging-web-env`.
  - Why: Rustkins credential scan reports these as missing. The Rustkins jobs stop at the credential lookup. Jenkins also fails for `Flutter-Base-App`, `Shipwright-Crew-Orchestrator`, and `TaskNinja.Work`, but at later steps.
  - Done when: reruns of these jobs no longer stop with `credential '<name>' not found`.
