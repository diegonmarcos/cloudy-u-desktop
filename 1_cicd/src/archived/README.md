# archived workflows

Workflow sources taken out of the active set (`1_cicd/src/cicd`), kept for the record. Nothing here is generated into `.github/workflows`.

| file | archived | why |
|---|---|---|
| `ship-my-konsole-iso.yml` | 2026-12-22, #2208 (owner-approved) | It built `ca_ventoy_fallback_usb/my-konsole`, which was removed in desktop commit 555cf8eb when the OS flakes moved to the private configs repo (`Linux-Desktop/b2-surface-8pro/deb-os-configs/af_ventoy_fallback_usb/my-konsole`). Its push paths could never match again and a manual run would fail. The rescue partition now boots natively (commit 187b45f0), so the ISO build is not needed. |
