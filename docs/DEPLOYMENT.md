# Deployment Tips

## `sapnwrfc.dll` not found (Windows)

At runtime, Windows must be able to load `sapnwrfc.dll`. Two options:

- **PATH**: add `nwrfcsdk\lib` to the system `PATH`
- **Same directory**: copy `sapnwrfc.dll` next to the exe

If startup complains about a "DLL entry point not found" and the like, it's usually a PATH issue.

## Startup failure: connection-related

```
Configuration load failed: missing required environment variable: SAP_ASHOST
```
→ `.env` is incomplete; see [CONFIGURATION.md](./CONFIGURATION.md).

```
RFC call error (code: 2): ...
```
Can't reach SAP: verify `ASHOST`/`SYSNR` network reachability, account/password, and the `CLIENT` client number.

> Note: the strings above mirror the actual startup/RFC messages. Depending on the build, the program currently emits these messages in Chinese; match on the error code / SAP RC rather than the exact wording.

## Service deployment

- Register the binary as a boot-start service with systemd / NSSM / Windows Service
- Only listen on `0.0.0.0:3000` on an internal network; for external access, add a reverse proxy (Nginx) + auth + HTTPS
- Consider setting `SAP_LISTEN_ADDR` to bind to the internal NIC only
- Docker: `docker compose up -d --build` after `.env` is set (including `SAP_SDK_HOST_PATH` — the absolute **host** path of the Linux SDK directory, mounted into the container at `/app/nwrfcsdk`). See the README [Docker section](../README.md#option-2-docker-deployment)

## Trust boundary

This service does **no** authentication on its own. Anyone who can reach the listen port can execute any RFC with the configured SAP account. Always place it on a controlled network or add a layer of gateway authentication (`SAP_API_KEY`, reverse proxy, network policy).
