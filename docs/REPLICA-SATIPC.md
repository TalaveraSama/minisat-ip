# Modo réplica (cliente SAT>IP, `satipc`) — minisatip-rs 0.2.0

Con este modo, un servidor **sin tarjeta DVB** (por ejemplo la nube,
`10.0.20.22`) toma los sintonizadores de otro servidor SAT>IP (casa,
`10.0.20.19`, con la TBS 6909X de 8 tuners) y los vuelve a ofrecer **como si
fueran suyos**. Los clientes (TVHeadend, Kodi, VLC, apps SAT>IP…) se conectan a
la réplica y no notan la diferencia: la réplica anuncia `DVBS2-8` en su
`desc.xml`, responde RTSP/HTTP y reenvía el flujo.

```
CASA 10.0.20.19                              NUBE 10.0.20.22 (réplica)
┌───────────────────────────────┐            ┌──────────────────────────────────────┐
│ TBS 6909X (8 × DVB-S2)        │            │ minisatip-rs -N -s 10.0.20.19        │
│ minisatip-rs  :554 / :8080    │◄── RTSP ──►│   --satip-tcp                        │
│ (instalado con: install.sh    │   (TCP,    │ 8 adaptadores "SAT>IP 10.0.20.19     │
│  casa)                        │   VPN)     │   :554 #0..#7"   :554 / :8080        │──► clientes
└───────────────────────────────┘            └──────────────────────────────────────┘
```

Índice:

1. [Instalación rápida con el instalador](#1-instalación-rápida-con-el-instalador)
2. [Migrar la nube desde la versión hecha con la otra IA](#2-migrar-la-nube-desde-la-versión-hecha-con-la-otra-ia)
3. [Instalación manual (sin instalador)](#3-instalación-manual-sin-instalador)
4. [Opciones de la réplica](#4-opciones-de-la-réplica)
5. [Cómo funciona](#5-cómo-funciona)
6. [Cambios de código, fichero por fichero](#6-cambios-de-código-fichero-por-fichero)
7. [Diferencias con la versión de la otra IA](#7-diferencias-con-la-versión-de-la-otra-ia)
8. [Verificación y diagnóstico](#8-verificación-y-diagnóstico)
9. [Limitaciones conocidas](#9-limitaciones-conocidas)
10. [Rollback](#10-rollback)
11. [Seguridad](#11-seguridad)

---

## 1. Instalación rápida con el instalador

El release publica binarios estáticos para **x86_64** y **aarch64** (no hace
falta instalar Rust) y el script `install.sh`. El instalador:

- descarga el binario del release y verifica su SHA-256 (o compila con
  `--source`, o usa uno local con `--bin`),
- guarda la versión anterior en `/usr/local/bin/minisatip-rs.anterior`,
- crea el usuario de sistema `minisatip` (en modo casa, con el grupo `video`
  para acceder a `/dev/dvb`),
- escribe las opciones en `/etc/default/minisatip-rs` y la unidad
  `/etc/systemd/system/minisatip-rs.service` (con `CAP_NET_BIND_SERVICE` para
  usar el puerto 554 sin root, y `Restart=always`),
- en modo réplica, escribe `/etc/sysctl.d/99-minisatip-rs.conf` (buffers de
  red de 32 MB),
- arranca el servicio y muestra los tuners anunciados.

Se puede volver a ejecutar para actualizar. No borra nada fuera de lo suyo.

### Servidor de casa (10.0.20.19)

```bash
curl -fsSL https://github.com/TalaveraSama/minisat-ip/releases/latest/download/install.sh \
  | sudo sh -s -- casa
```

### Servidor réplica (nube, 10.0.20.22)

```bash
curl -fsSL https://github.com/TalaveraSama/minisat-ip/releases/latest/download/install.sh \
  | sudo sh -s -- replica -s 10.0.20.19 -n nube
```

Por defecto la réplica usa **RTP sobre TCP intercalado** (`--satip-tcp`), que
es lo que eliminó la pérdida de paquetes a través de la VPN (ver §5.3). Para
usar UDP en una LAN: añade `--udp`.

Opciones útiles del instalador (todas: `sh install.sh --help`):

| Opción | Para qué |
|---|---|
| `-s HOST[:PUERTO]` | Servidor de origen (repetible para varios servidores distintos) |
| `--udp` | RTP por UDP en vez de TCP (solo en LAN) |
| `-y` / `-x` | Puertos RTSP / HTTP (554 / 8080) |
| `-n NOMBRE` | Nombre anunciado (`nube` por defecto en réplica) |
| `--extra "ARGS"` | Más opciones de `minisatip-rs`, p. ej. `--extra "--satip-all-pids"` |
| `--disable SERVICIO` | Detiene y deshabilita otro servicio que ocupe los puertos (no lo borra) |
| `--ufw-from RED` | Abre 554/8080 en ufw **solo** para esa red (p. ej. `10.0.20.0/24`) |
| `--version v0.2.0` | Instalar una versión concreta |
| `--source` | Compilar con `cargo` en vez de descargar (otras arquitecturas) |
| `--bin FICHERO` | Instalar un binario ya compilado |

Para cambiar opciones después:

```bash
sudo nano /etc/default/minisatip-rs      # línea MINISATIP_ARGS="..."
sudo systemctl restart minisatip-rs
```

---

## 2. Migrar la nube desde la versión hecha con la otra IA

En `10.0.20.22` ahora mismo corre el binario compilado desde
`~/minisatip-rs` (con el `src/satip.rs` de la otra IA) mediante
`minisatip-rs.service`, y `minisatip-nube.service` (C) está deshabilitado como
respaldo. La línea de comandos es **compatible**: `-f -N --satip-tcp -s
10.0.20.19 -y 554 -x 8080 -I nube` funciona igual con esta versión.

```bash
# 1) guardar lo actual (el instalador también guarda .anterior, esto es extra)
sudo cp /usr/local/bin/minisatip-rs /usr/local/bin/minisatip-rs.otra-ia
sudo cp /etc/systemd/system/minisatip-rs.service ~/minisatip-rs.service.otra-ia

# 2) instalar la versión del release como réplica
curl -fsSL https://github.com/TalaveraSama/minisat-ip/releases/latest/download/install.sh \
  | sudo sh -s -- replica -s 10.0.20.19 -n nube

# 3) comprobar
curl -s http://127.0.0.1:8080/desc.xml | grep -o 'DVBS2-[0-9]*'      # → DVBS2-8
journalctl -u minisatip-rs -n 30 --no-pager
```

Notas de la migración:

- **Usa un solo `-s 10.0.20.19`.** Casa tiene 8 tuners físicos; repetir `-s`
  con el mismo host crea 16 adaptadores, pero los 8 de más fallarían con
  `503` porque casa no tiene más tuners libres. Repite `-s` solo para
  servidores **distintos**.
- La opción `-M/--satip-http` de la otra versión **no existe aquí**: `-M` en
  minisatip es el multiplicador de señal. Si casa sirve el `desc.xml` en un
  puerto distinto de 8080, usa `--satip-http PUERTO`.
- La otra versión siempre pedía `pids=all` (~55 Mbit/s por tuner aunque se
  vea un solo canal). Esta pide **solo los PIDs que piden los clientes** (un
  canal ≈ 5–15 Mbit/s). Si algún cliente necesitara el TS completo y no lo
  pide, añade `--extra "--satip-all-pids"` para el comportamiento anterior.
- El código fuente de `~/minisatip-rs` no se toca. Si quieres usarlo para
  compilar esta versión: `cd ~/minisatip-rs && git stash && git pull` (el
  `git stash` guarda los cambios de la otra IA, no los borra).

---

## 3. Instalación manual (sin instalador)

```bash
# compilar (Rust >= 1.88; https://rustup.rs) o descargar el .tar.gz del release
git clone -b arena/72980405-minisat-ip https://github.com/TalaveraSama/minisat-ip.git
cd minisat-ip && cargo build --release
sudo install -m 755 target/release/minisatip-rs /usr/local/bin/

# buffers de red (réplica)
sudo tee /etc/sysctl.d/99-minisatip-rs.conf >/dev/null <<'CONF'
net.core.rmem_max = 33554432
net.core.wmem_max = 33554432
net.core.rmem_default = 33554432
net.core.wmem_default = 33554432
net.core.netdev_max_backlog = 5000
CONF
sudo sysctl -p /etc/sysctl.d/99-minisatip-rs.conf
```

Unidad systemd de la réplica (`/etc/systemd/system/minisatip-rs.service`):

```ini
[Unit]
Description=minisatip-rs SAT>IP (réplica de casa)
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/minisatip-rs -f -N --satip-tcp -s 10.0.20.19 -y 554 -x 8080 -I nube
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload && sudo systemctl enable --now minisatip-rs
```

En casa la unidad es igual con `ExecStart=/usr/local/bin/minisatip-rs -f`.

---

## 4. Opciones de la réplica

| Opción | Descripción |
|---|---|
| `-s, --satip-servers ESPEC[,ESPEC…]` | Servidor SAT>IP remoto. Repetible. Formato de minisatip: `[*][DELSYS[-N]:][FE@]HOST[:PUERTO]` |
| `-O, --satip-tcp` | Recibir el RTP dentro de la conexión RTSP (TCP). **Recomendado por Internet/VPN** |
| `-6, --satip-xml URL` | Como `-s`, pero indicando la URL del `desc.xml` (`http://host:puerto/desc.xml`) |
| `--satip-http PUERTO` | Puerto HTTP del `desc.xml` remoto (8080) |
| `--satip-receive-buffer KB` | `SO_RCVBUF` de los sockets RTP/UDP (32768 KB = 32 MB) |
| `--satip-all-pids` | Pedir siempre el TS completo (`pids=all`) |
| `-N` | No usar adaptadores DVB locales (la nube no tiene) |

Ejemplos de `-s`:

| Valor | Significado |
|---|---|
| `10.0.20.19` | Lee `http://10.0.20.19:8080/desc.xml`; `DVBS2-8` → 8 adaptadores; RTSP en 554 (o el puerto de `X-SATIP-RTSP-Port`) |
| `10.0.20.19:8554` | Igual, con RTSP en 8554 |
| `dvbs2-4:10.0.20.19` | 4 tuners DVB-S2 **sin leer** el `desc.xml` (si casa no sirve HTTP) |
| `dvbs2:3@10.0.20.19` | 1 tuner que siempre pide el frontend 3 de casa (`fe=3`) |
| `*10.0.20.19` | Invierte `--satip-tcp` solo para este servidor |

Si el `desc.xml` no responde tras 3 intentos, se asume 1 tuner DVB-S2 y se
avisa en el log. En ese caso fija el número con `dvbs2-8:HOST`.

---

## 5. Cómo funciona

### 5.1 Ciclo de una sesión remota

Por cada adaptador remoto en uso la réplica mantiene **una sesión RTSP** con
casa:

1. Un cliente pide a la réplica `freq=11494&pol=h&msys=dvbs2&sr=22000&pids=0,17,18`.
2. La réplica elige un adaptador libre (o comparte uno ya sintonizado a ese
   múltiplex) y abre la sesión remota:
   `SETUP rtsp://10.0.20.19:554/?src=1&freq=11494&pol=h&msys=dvbs2&sr=22000&…&pids=none`
   con `Transport: RTP/AVP/TCP;interleaved=0-1` (o `client_port=` en UDP),
   y después `PLAY rtsp://10.0.20.19:554/stream=N`.
3. Envía `PLAY …/stream=N?pids=0,17,18`: **la unión de los PIDs que piden
   todos los clientes** de ese adaptador. Cada vez que un cliente añade o quita
   PIDs, la réplica actualiza la lista remota.
4. Los paquetes RTP llegan (intercalados `$`, canal 0, o por UDP). Se quita la
   cabecera RTP (con CSRC, extensión y relleno), el TS va a un buffer de 16 MB
   y el hilo lector del adaptador lo reparte a los clientes como si viniera de
   `/dev/dvb/…/dvr0`.
5. Los informes RTCP de casa (`tuner=1,nivel,lock,calidad,…`) se convierten en
   la señal que la réplica muestra a sus clientes y en `state.json`.
6. Cada `timeout/2` segundos (5–25 s) se envía `GET_PARAMETER` como keep-alive.
7. Cuando el adaptador queda sin clientes durante `-Z` segundos (30), o se
   resintoniza a otro múltiplex, se envía `TEARDOWN` y se cierra la sesión:
   el tuner de casa queda libre.

### 5.2 Caídas y reconexión

Una sesión remota se marca como caída si casa cierra la conexión, responde
`454 Session Not Found`, o no contesta a un keep-alive en 10 s. Entonces:

- si el adaptador aún tiene clientes, la réplica **reabre la sesión
  automáticamente** con la misma sintonía (como máximo un intento cada 10 s);
- un cliente que pida ese múltiplex hace que se resintonice en el acto.

### 5.3 UDP o TCP

La medición de la otra IA en la VPN (TP 10970, 12 s) fue concluyente:

| Transporte casa → nube | Errores de continuidad |
|---|---|
| RTP/UDP | 3.812 – 5.353 |
| RTP/TCP intercalado (`--satip-tcp`) | 1 (igual que en origen) |

El túnel pierde/reordena datagramas a 55 Mbit/s; TCP los retransmite. Por eso
el instalador activa `--satip-tcp` por defecto y la réplica avisa en el log si
se usa UDP hacia una IP pública. En UDP se fija `SO_RCVBUF` a 32 MB (para que
el kernel lo permita hace falta el sysctl de `rmem_max`).

---

## 6. Cambios de código, fichero por fichero

Para quien quiera revisar o reproducir los cambios (commit de la rama
`arena/72980405-minisat-ip`, versión 0.2.0). Todo es biblioteca estándar, sin
dependencias nuevas.

### `src/satip.rs` (nuevo)

| Elemento | Función |
|---|---|
| `ServerSpec`, `parse_server`, `parse_xml_url` | Interpretan `-s` y `--satip-xml` |
| `probe`, `parse_description`, `parse_caps` | Descargan el `desc.xml` remoto; leen `X_SATIPCAP` (`DVBS2-8,DVBT-2` → `[(DVBS2,8),(DVBT,2)]`), `friendlyName` y `X-SATIP-RTSP-Port` |
| `resolve_servers` | Convierte cada `-s` en `RemoteTarget` + número de tuners (3 reintentos) |
| `tuning_query` | Convierte un `Transponder` a la URL SAT>IP (`src,fe,freq,pol,msys,sr,ro,mtype,plts,fec,bw,gi,tmode,specinv,isi/plp,t2id,sm,c2tft,ds,plsm,plsc`). Probado ida y vuelta con el parser del servidor |
| `pids_param` | PIDs a pedir al remoto (`all`, `none`, `0,17,18`) |
| `RemoteSession::open` | `SETUP` + `PLAY`, lee `Session`, `timeout` y `com.ses.streamID`; lanza los hilos |
| `RemoteSession::set_pids` | `PLAY …?pids=` cuando cambian los PIDs |
| `Drop for RemoteSession` | `TEARDOWN` y cierre del socket |
| `control_loop` | Lee respuestas y tramas `$` de la conexión RTSP, keep-alive, detecta caídas |
| `udp_loop` | Recibe RTP/RTCP por UDP |
| `rtp_payload`, `parse_rtcp_signal` | Desencapsulado RTP y lectura de la señal del RTCP APP "SES1" |
| `TsBuffer` | Cola acotada (16 MB) entre red y lector; si se llena descarta y cuenta |

### `src/adapter.rs`

- `AdapterKind::SatIp { target, index }`: nuevo tipo de adaptador.
- `SourceDesc::Remote` / `Source::Remote`: el lector consume del `TsBuffer`.
- `AdapterCtl::ensure_open` crea el buffer (no abre `/dev/dvb`);
  `AdapterCtl::tune` cierra la sesión anterior y abre otra con la nueva
  sintonía; `sync_filters` traduce los filtros PID a `PLAY ?pids=`;
  `close` hace `TEARDOWN`.
- `AdapterCtl::tuned_to` / `remote_failed`: una sesión remota caída cuenta
  como "no sintonizado", así se reabre.
- `discover`: añade N adaptadores por cada `-s`, llamados
  `SAT>IP host:puerto #i`.
- La señal (`signal`) pasa a `Arc<SignalStats>` para que la actualice el hilo
  de red; `poll_signal` no toca los adaptadores remotos.

### `src/server.rs`

- `assign` usa `tuned_to` en las tres comprobaciones (reutilizar, compartir,
  resintonizar).
- `housekeeping` llama a `recover_remote_sessions` (reconexión automática).
- `state.json`: cada stream incluye ahora `"pids"`.

### `src/config.rs`

- Campos `satip_servers`, `satip_tcp`, `satip_http_port`, `satip_rcvbuf`,
  `satip_all_pids` y sus opciones (`-s`, `-O`, `-6`, `--satip-http`,
  `--satip-receive-buffer`, `--satip-all-pids`), más la ayuda de `--help`.

### Otros

- `src/sys.rs`: constante `SO_RCVBUF` (también para MIPS).
- `src/lib.rs`: `pub mod satip;`. `src/main.rs`: el aviso de "sin adaptadores"
  menciona `-s`.
- Tests: 6 unitarios nuevos en `satip.rs`, 1 en `config.rs`, y el *end-to-end*
  `replica_of_remote_server` (`tests/e2e.rs`), que arranca un "casa" con un
  tuner virtual y dos réplicas (UDP y TCP), ve un canal a través de cada una y
  comprueba que a casa solo se le piden los PIDs necesarios.
- `install.sh`, `.github/workflows/release.yml` (binarios estáticos musl para
  x86_64 y aarch64) y un job de CI que prueba el instalador de verdad en un
  runner con systemd.

---

## 7. Diferencias con la versión de la otra IA

Se reimplementó a partir de su documentación (su código no estaba en el
repositorio). Comparación:

| Aspecto | Otra IA | Esta versión |
|---|---|---|
| Opciones | `-s`, `--satip-tcp`, `-M/--satip-http` | `-s`, `-O/--satip-tcp`, `--satip-http`, `-6/--satip-xml`, `--satip-receive-buffer`, `--satip-all-pids` (compatibles con minisatip; `-M` queda libre) |
| Formato de `-s` | `HOST[:PUERTO]` | El de minisatip: `[*][DELSYS[-N]:][FE@]HOST[:PUERTO]` |
| PIDs pedidos a casa | Siempre `pids=all` (~55 Mbit/s/tuner) | Solo los necesarios; `--satip-all-pids` para el modo anterior |
| Sesión RTSP | `DESCRIBE → SETUP → PLAY`, supone `stream=1` | `SETUP → PLAY`, usa `com.ses.streamID` (correcto con varias sesiones en casa) |
| Caída del remoto | Se re-sintoniza cuando un cliente vuelve a pedir | Además reconexión automática cada 10 s mientras haya clientes |
| Señal | Valores fijos | Leída del RTCP de casa (nivel, lock, calidad) |
| RTP | Quita 12 bytes fijos | Respeta CSRC, extensión y relleno |
| UDP | Lotes de 128 datagramas | Un datagrama por `recv` (el cuello de botella real era la VPN; usa TCP) |
| Buffer | 16 MB | 16 MB |
| Tests | 46 | 49 (incluye e2e de réplica UDP y TCP) |
| Distribución | Compilado a mano en la nube | Release con binarios + `install.sh` |

---

## 8. Verificación y diagnóstico

```bash
# en la réplica (nube)
systemctl status minisatip-rs --no-pager
curl -s http://127.0.0.1:8080/desc.xml | grep -o 'DVBS2-[0-9]*'          # DVBS2-8
curl -s http://127.0.0.1:8080/state.json | python3 -m json.tool | less
journalctl -u minisatip-rs -f

# probar un canal a través de la réplica (TS crudo por HTTP, 10 s)
curl -s -o /tmp/prueba.ts --max-time 10 \
  "http://10.0.20.22:8080/?msys=dvbs2&freq=10970&pol=v&sr=27900&pids=0,1,16,17"
ls -l /tmp/prueba.ts

# en casa: ver qué pide la réplica (campo "pids" de cada stream)
curl -s http://10.0.20.19:8080/state.json | python3 -m json.tool | grep -E '"(pids|type|client)"'
```

Mensajes del log y su significado:

| Mensaje | Qué pasa |
|---|---|
| `SAT>IP 10.0.20.19: "…" offers 8xdvbs2` | `desc.xml` leído, 8 adaptadores creados |
| `attempt 1/3 failed` / `capabilities unknown, assuming 1 DVB-S2 tuner` | No se pudo leer el `desc.xml` de casa (VPN caída, puerto HTTP distinto → `--satip-http`) |
| `adapterN: SAT>IP session … (RTP/TCP)` | Sesión remota abierta |
| `remote replied 503 …` | Casa no tiene tuners libres para ese múltiplex |
| `remote SAT>IP session lost, reconnecting` | Caída detectada; reintento automático |
| `RTP over UDP across the Internet loses packets` | Estás usando UDP hacia una IP pública: usa `--satip-tcp` |

---

## 9. Limitaciones conocidas

1. **Sintonía síncrona**: abrir una sesión remota tarda lo que tarde casa en
   responder (típicamente < 1 s; tope 3 s de conexión + 5 s de respuesta).
   Mientras, otras peticiones a la réplica esperan.
2. El **`desc.xml` remoto se lee solo al arrancar**. Si casa estaba caída en
   ese momento, reinicia la réplica después (o fija `dvbs2-8:10.0.20.19`, que
   no depende del `desc.xml`).
3. Tuners multiestándar: si el remoto anuncia `DVBS2-1,DVBT-1` por un mismo
   tuner físico, la réplica crea 2 adaptadores (igual que minisatip).
4. Sin multicast hacia casa; sin IPv6 en `-s` con puerto.
5. **Sin descifrado**: el flujo pasa tal cual. El descifrado se hace en casa
   (Astra + NCAM) o en el cliente, como hasta ahora.
6. Las peticiones `fe=` de los clientes se refieren a los adaptadores de la
   réplica, no a los de casa (para fijar un frontend remoto: `FE@HOST`).

---

## 10. Rollback

| Qué | Cómo |
|---|---|
| Volver al binario anterior | `sudo cp /usr/local/bin/minisatip-rs.anterior /usr/local/bin/minisatip-rs && sudo systemctl restart minisatip-rs` |
| Volver al binario de la otra IA | `sudo cp /usr/local/bin/minisatip-rs.otra-ia /usr/local/bin/minisatip-rs && sudo systemctl restart minisatip-rs` (si hiciste la copia del §2) |
| Volver a la unidad anterior | `sudo cp /etc/systemd/system/minisatip-rs.service.anterior /etc/systemd/system/minisatip-rs.service && sudo systemctl daemon-reload && sudo systemctl restart minisatip-rs` |
| Volver al relay C | `sudo systemctl disable --now minisatip-rs && sudo systemctl enable --now minisatip-nube` |
| Quitar los buffers de red | `sudo rm /etc/sysctl.d/99-minisatip-rs.conf && sudo sysctl --system` |
| Pasar a UDP | quitar `--satip-tcp` en `/etc/default/minisatip-rs` y reiniciar |

---

## 11. Seguridad

SAT>IP **no tiene autenticación**: quien llegue al puerto 554/8080 puede usar
los tuners. Recomendaciones:

- La réplica habla con casa por la **VPN** (`10.0.20.x`); no abras 554/8080 de
  casa a Internet.
- En la nube, limita el acceso con el firewall a las redes de tus clientes:
  `install.sh … --ufw-from 10.0.20.0/24` o
  `sudo ufw allow from RED to any port 554,8080 proto tcp`.
- Si necesitas clientes en Internet, mejor que entren por la VPN o por
  TVHeadend con usuario y contraseña delante.
- Nunca guardes credenciales del softcam en este repositorio ni en los logs.
