# minisatip-rs

Servidor **SAT>IP** para adaptadores DVB de Linux (DVB‑S/S2, DVB‑T/T2, DVB‑C), reescrito en **Rust** a partir de [minisatip](https://github.com/catalinii/minisatip) (C++).

Toma la señal de tus sintonizadores y la sirve en la red. Los clientes SAT>IP (Kodi, TVHeadend, VLC, apps de móvil y TV, etc.) la descubren solos y la reciben por **RTSP/RTP** (UDP o TCP) o por **HTTP**.

- **Cero dependencias externas**: solo la biblioteca estándar de Rust. Las pocas llamadas a libc (`ioctl`, `poll`, `sendmmsg`…) y la ABI DVB del kernel están declaradas a mano y verificadas con *asserts* de tamaño en compilación.
- Unas **7.000 líneas** (≈6.600 de código + tests) frente a las ~28.500 de C++ del original, porque se centra en el núcleo del servidor.
- **Modo réplica** (cliente SAT>IP): un servidor sin tarjeta, por ejemplo en la nube, vuelve a ofrecer los tuners de otro servidor SAT>IP como si fueran suyos. Ver [docs/REPLICA-SATIPC.md](docs/REPLICA-SATIPC.md).
- **49 tests**, incluidos *end‑to‑end* que arrancan el binario real con un sintonizador virtual (RTSP/UDP, RTSP/TCP, HTTP, SDP, JSON, apagado limpio) y una réplica encadenada a otro servidor.

## Instalación rápida (binarios del release)

```bash
# servidor con tarjeta DVB (casa)
curl -fsSL https://github.com/TalaveraSama/minisat-ip/releases/latest/download/install.sh | sudo sh -s -- casa

# servidor réplica sin tarjeta (nube) que re-sirve los tuners de casa
curl -fsSL https://github.com/TalaveraSama/minisat-ip/releases/latest/download/install.sh | sudo sh -s -- replica -s 10.0.20.19
```

El instalador descarga el binario estático (x86_64 o aarch64) y verifica su SHA‑256. Crea el servicio systemd `minisatip-rs`, con sus opciones en `/etc/default/minisatip-rs`, y guarda la versión anterior para *rollback*. `sh install.sh --help` muestra todas las opciones.

## Compilar y ejecutar

```bash
cargo build --release
./target/release/minisatip-rs -f                  # en primer plano, puertos estándar (RTSP 554 requiere root)
./target/release/minisatip-rs -f -y 8554 -x 8080  # sin root
```

Probar **sin hardware**: un sintonizador virtual que reproduce un fichero TS en bucle a la tasa indicada.

```bash
./target/release/minisatip-rs -f -N -y 8554 --virtual /ruta/mux.ts@20
vlc "rtsp://127.0.0.1:8554/?src=1&freq=11494&pol=h&msys=dvbs2&sr=22000&pids=0,17,18"
curl -o salida.ts "http://127.0.0.1:8080/?src=1&freq=11494&pol=h&msys=dvbs2&sr=22000&pids=all"
```

- Estado en vivo: `http://<ip>:8080/` (panel web) y `http://<ip>:8080/state.json`.
- Descripción UPnP: `http://<ip>:8080/desc.xml`.

### Opciones principales

Son compatibles con las de minisatip:

| Opción | Descripción |
|---|---|
| `-f` | Primer plano (por defecto se ejecuta como demonio y registra en `/tmp/minisatip.log`) |
| `-y PUERTO` / `-x PUERTO` | Puerto RTSP (554) / HTTP (8080) |
| `-V IP` | Escucha solo en esa IP |
| `-P PUERTO` | Primer puerto RTP local (5500) |
| `-e 0-2,5` | Adaptadores habilitados |
| `-Y 0:dvbt,1:dvbs2` | Forzar sistemas de entrega por adaptador |
| `-L A:9750-10600-11700` | LNB en MHz (`*` = todos los adaptadores) |
| `-d A:[*@.]C-U` | Repeticiones DiSEqC committed/uncommitted (`*` = rápido; `@`/`.` = dirección 0x00/0x11) |
| `-q A:15-54-15-15-15-0` | Tiempos DiSEqC en ms |
| `-u A:SLOT-FREQ[-PIN]` / `-j …` | Unicable EN50494 / JESS EN50607 (`*FREQ` = solo 13 V) |
| `-H U:T` | Retardo máximo de agrupado para UDP:TCP en ms (25:50) |
| `-b X:Y` | Buffer de lectura / buffer DVR del kernel |
| `-Z SEG` | Cerrar adaptadores inactivos tras SEG segundos (30) |
| `-D N`, `-I NOMBRE`, `-G` | Device ID SAT>IP, nombre, desactivar SSDP |
| `--virtual FICHERO[@MBPS]` | Sintonizador virtual desde un TS |
| `--session-timeout`, `--max-streams`, `--client-send-buffer` | Límites y ajustes de sesión |
| `-s [*][DELSYS[-N]:][FE@]HOST[:PUERTO]` | **Réplica**: usar los tuners de un servidor SAT>IP remoto (repetible) |
| `-O`, `--satip-tcp` | Réplica: recibir el RTP dentro de la conexión RTSP (recomendado por Internet/VPN) |
| `--satip-http`, `--satip-xml`, `--satip-receive-buffer`, `--satip-all-pids` | Ajustes de la réplica ([detalle](docs/REPLICA-SATIPC.md#4-opciones-de-la-réplica)) |

`minisatip-rs --help` muestra la lista completa.

## Arquitectura

```
                 ┌──────────── hilo por adaptador ─────────────┐
 /dev/dvb/…/dvr ─┤ poll+read → resync 0x47 → agrupa ≤25-50 ms  │
 (o fichero TS)  │   → para cada suscriptor: bitmap de PIDs    │──► RTP/UDP (sendmmsg)
                 │     → RTP (7 TS/datagrama) / 42 TS por TCP  │──► RTP intercalado en RTSP
                 └─────────────────────────────────────────────┘──► HTTP (TS crudo)
                         ▲ snapshot Arc<Vec<Subscriber>> (sin bloqueo en la ruta de datos)
 RTSP (hilo/conexión) ─┐ │
 HTTP (hilo/conexión) ─┼─► Server (Mutex): sesiones, asignación de sintonizador,
 SSDP (1 hilo)         │   filtros PID de hardware, RTCP cada 200 ms, timeouts
 señal (1 hilo, 1 s) ──┘
```

| Módulo | Qué hace |
|---|---|
| `dvb/api.rs` | ABI del kernel DVB 5.x (structs `repr(C)`, ioctls calculados y verificados) |
| `dvb/mod.rs` | Modelo SAT>IP: parseo de URL (`msys`, `freq`, `pids`, `addpids`, `plsm`…), `fmtp`/descripción, tabla SNR |
| `dvb/frontend.rs` | Sintonía (secuencia 5.11), LNB, DiSEqC 1.0/1.1, Unicable/JESS, estadísticas v5 con *fallback* v3, filtros demux |
| `adapter.rs` | Hilo lector, fuente DVR o fichero con ritmo controlado, estado de control del adaptador |
| `server.rs` | Sesiones/streams, selección y compartición de sintonizadores, RTCP, keep-alive, `state.json`, SDP |
| `output.rs` | Salidas RTP/UDP, RTP/TCP intercalado y HTTP; RTCP SR+SDES+APP "SES1" |
| `proto.rs`, `rtsp.rs`, `http.rs`, `ssdp.rs` | Protocolos (respuestas compatibles con minisatip) |
| `satip.rs` | Cliente SAT>IP (modo réplica): `desc.xml` remoto, sesiones RTSP, RTP/UDP o intercalado, keep-alive y reconexión |
| `config.rs` | Línea de comandos compatible con minisatip |

## Mejoras respecto al original en C++

**Seguridad de memoria.** El original maneja buffers con `char[]`, `sprintf`/`strcatf` y aritmética de punteros. Aquí todo el parseo de red trabaja sobre *slices* con límites comprobados. El único `unsafe` está aislado en `sys.rs` (FFI de libc), documentado y con la ABI verificada en compilación.

**Ruta de datos más eficiente:**
- **Filtro de PIDs con bitmap** de 8192 bits: una operación por paquete TS, en vez de recorrer listas de PIDs.
- **`sendmmsg`** envía hasta 64 datagramas RTP por llamada al sistema, con *fallback* automático a `send()`.
- **Sin bloqueos en la ruta caliente.** El lector de cada adaptador usa una instantánea inmutable (`Arc`) de sus suscriptores. Los cambios de sesión la sustituyen sin pausar el flujo.
- **Un cliente lento no frena a los demás.** Los sockets RTP son no bloqueantes, y cada conexión TCP/HTTP tiene su propio hilo escritor con una cola acotada. Si el cliente no lee, se descartan solo *sus* paquetes y queda registrado en `dropped`.
- **Un hilo por adaptador.** Varios sintonizadores aprovechan varios núcleos, mientras que el bucle principal de minisatip procesa todos los sockets en un solo hilo.
- Los buffers de trabajo se reutilizan, así que no hay asignaciones de memoria por paquete en UDP.

**Robustez:**
- Resincronización automática con el byte `0x47` si se pierde la alineación TS (se contabiliza en `sync_errors`).
- Tras cada resintonización se descartan los datos antiguos del buffer del kernel.
- Los *mutex* envenenados se recuperan, de modo que un fallo en un hilo de cliente no tumba el servidor.
- Apagado limpio con SIGTERM/SIGINT: *byebye* SSDP, cierre de sesiones y liberación de los dispositivos.
- Las respuestas de PLAY se encolan **antes** del primer paquete de vídeo, también en TCP intercalado.

**Operación:**
- Panel web en `/` y `state.json` ampliado con señal, SNR en dB, BER, bytes, paquetes descartados, *user-agent* y número de sintonías.
- Sintonizadores virtuales (`--virtual`) para desarrollar y probar sin hardware.
- Se reutiliza el formato de `bootid` de minisatip (`bootid deviceid uuid`), así que el UUID se conserva al migrar.

### Rendimiento orientativo

Resultados de `cargo test --release --test bench -- --ignored --nocapture` en un runner de GitHub Actions (1 núcleo, datos sintéticos):

| Operación | Resultado |
|---|---|
| Filtrar 4 de 64 PIDs + empaquetar RTP | ≈ 33 M paquetes TS/s (≈ 50 Gbit/s de salida) |
| Empaquetar RTP con todos los PIDs | ≈ 159 M paquetes TS/s |
| UDP con `sendmmsg` frente a `send()` (loopback) | ≈ 250 k frente a ≈ 231 k datagramas/s |

Un múltiplex de satélite completo ronda los 50–80 Mbit/s. El procesado en espacio de usuario deja de ser el cuello de botella: lo son el kernel y la red. No se ha hecho una comparación directa con el binario C++ en el mismo banco de pruebas.

## Estado y alcance

Esta versión se centra en el núcleo SAT>IP. Ya implementado:
- SSDP
- RTSP: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN y GET_PARAMETER
- RTP por UDP unicast/multicast y por TCP intercalado
- Streaming HTTP
- Selección y compartición de sintonizadores
- DiSEqC, Unicable y JESS
- Estadísticas de señal
- Cliente SAT>IP (`satipc`, modo réplica)

**Pendiente** respecto a minisatip:
- Descifrado CA/CI y DDCI, dvbapi/oscam y `libdvbcsa`.
- Netceiver.
- Reescritura de PMT/PSI.
- `--virtual-diseqc`, `--diseqc-multi` y `--absolute-src`.
- SRT, playlists M3U e IPv6 en SSDP.

Opciones de minisatip como `-l`/`-v` (módulos de log) se aceptan, pero solo ajustan el nivel de detalle global.

## Desarrollo

```bash
cargo test                       # unitarios + end-to-end
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

La CI (`.github/workflows/ci.yml`) ejecuta build, tests, clippy y rustfmt en cada *push*. Además prueba `install.sh` en un sistema con systemd: instala una réplica de un servidor con tuner virtual y recibe un canal a través de ella.

Para publicar una versión, sube una etiqueta `vX.Y.Z`. El workflow `.github/workflows/release.yml` compila binarios estáticos (musl) para x86_64 y aarch64, ejecuta los tests en ambas arquitecturas y publica el release con los `.tar.gz`, sus `.sha256` e `install.sh`.

## Licencia y créditos

Basado en el diseño y el comportamiento de [minisatip](https://github.com/catalinii/minisatip) de Catalin Toda y colaboradores, que se distribuye bajo GPL‑2.0. Como obra derivada, este proyecto se distribuye también bajo **GPL‑2.0 o posterior** (ver `COPYING`).
