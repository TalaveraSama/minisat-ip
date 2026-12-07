#!/bin/sh
# Instalador de minisatip-rs (servidor SAT>IP en Rust).
#
#   Servidor de CASA (con tarjeta DVB):
#     curl -fsSL https://github.com/TalaveraSama/minisat-ip/releases/latest/download/install.sh | sudo sh -s -- casa
#
#   Servidor RÉPLICA (nube, sin tarjeta; re-sirve los tuners de casa):
#     curl -fsSL https://github.com/TalaveraSama/minisat-ip/releases/latest/download/install.sh | sudo sh -s -- replica -s 10.0.20.19
#
# Se puede ejecutar varias veces: actualiza el binario y regenera la unidad
# systemd. Guarda la versión anterior para rollback y nunca borra otros
# servicios ni ficheros.
set -eu

REPO="TalaveraSama/minisat-ip"
BRANCH="arena/72980405-minisat-ip"
BIN=/usr/local/bin/minisatip-rs
UNIT=/etc/systemd/system/minisatip-rs.service
DEFAULTS=/etc/default/minisatip-rs
SYSCTL=/etc/sysctl.d/99-minisatip-rs.conf

MODE=""
VERSION="latest"
SERVERS=""
TCP=1
RTSP_PORT=554
HTTP_PORT=8080
NAME=""
EXTRA=""
FROM_SOURCE=0
LOCAL_BIN=""
DISABLE=""
NO_START=0
UFW_FROM=""

usage() {
	cat <<EOF
Uso: install.sh casa|replica [opciones]

Modos:
  casa       servidor con adaptadores DVB locales (p. ej. TBS 6909X)
  replica    servidor sin tarjeta que replica los tuners de otro SAT>IP

Opciones:
  -s HOST[:PUERTO]   servidor SAT>IP de origen (réplica). Repetible: cada -s
                     añade todos los tuners que anuncie su desc.xml
  --udp              la réplica recibe RTP por UDP (por defecto TCP
                     intercalado, recomendado a través de Internet/VPN)
  -y PUERTO          puerto RTSP (554)
  -x PUERTO          puerto HTTP (8080)
  -n NOMBRE          nombre del servidor (casa: minisatip-rs, réplica: nube)
  --extra "ARGS"     argumentos adicionales para minisatip-rs
  --version vX.Y.Z   versión del release a instalar (por defecto la última)
  --bin FICHERO      instalar este binario en vez de descargarlo
  --source           compilar desde el código con cargo en vez de descargar
  --disable SERVICIO detener y deshabilitar ese servicio (p. ej.
                     minisatip-nube) para liberar los puertos; NO lo borra
  --ufw-from RED     abrir los puertos en ufw solo para RED
                     (p. ej. 10.0.20.0/24); nunca abre a todo Internet
  --no-start         instalar sin arrancar el servicio
  -h, --help         esta ayuda
EOF
}

die() { echo "ERROR: $*" >&2; exit 1; }
info() { echo "==> $*"; }
need_arg() { [ $# -ge 2 ] && [ -n "$2" ] || die "$1 necesita un valor"; }

[ $# -gt 0 ] || { usage; exit 1; }
case "$1" in
casa | replica) MODE="$1"; shift ;;
-h | --help) usage; exit 0 ;;
*) die "primer argumento: casa o replica (ver --help)" ;;
esac

while [ $# -gt 0 ]; do
	case "$1" in
	-s)
		need_arg "$@"
		case "$2" in *[!A-Za-z0-9.:~*@/_-]*) die "-s: host no válido: $2" ;; esac
		SERVERS="$SERVERS -s $2"
		shift 2
		;;
	--udp) TCP=0; shift ;;
	-y) need_arg "$@"; RTSP_PORT="$2"; shift 2 ;;
	-x) need_arg "$@"; HTTP_PORT="$2"; shift 2 ;;
	-n) need_arg "$@"; NAME="$2"; shift 2 ;;
	--extra) need_arg "$@"; EXTRA="$2"; shift 2 ;;
	--version) need_arg "$@"; VERSION="$2"; shift 2 ;;
	--bin) need_arg "$@"; LOCAL_BIN="$2"; shift 2 ;;
	--source) FROM_SOURCE=1; shift ;;
	--disable) need_arg "$@"; DISABLE="$DISABLE $2"; shift 2 ;;
	--ufw-from) need_arg "$@"; UFW_FROM="$2"; shift 2 ;;
	--no-start) NO_START=1; shift ;;
	-h | --help) usage; exit 0 ;;
	*) die "opción desconocida: $1 (ver --help)" ;;
	esac
done

case "$NAME" in *[!A-Za-z0-9._-]*) die "-n: usa solo letras, números, . _ -" ;; esac
[ "$(uname -s)" = Linux ] || die "solo Linux"
[ "$(id -u)" -eq 0 ] || die "ejecuta como root (sudo)"
if [ "$MODE" = replica ] && [ -z "$SERVERS" ]; then
	die "el modo replica necesita al menos un -s HOST (el servidor de casa)"
fi

case "$(uname -m)" in
x86_64 | amd64) ARCH=x86_64 ;;
aarch64 | arm64) ARCH=aarch64 ;;
*) ARCH="$(uname -m)" ;;
esac

fetch() { # url destino
	if command -v curl >/dev/null 2>&1; then
		curl -fsSL "$1" -o "$2"
	elif command -v wget >/dev/null 2>&1; then
		wget -qO "$2" "$1"
	else
		die "hace falta curl o wget"
	fi
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# ------------------------------------------------------------------ binario
install_bin() {
	if [ -f "$BIN" ]; then
		cp -p "$BIN" "$BIN.anterior"
		info "binario anterior guardado en $BIN.anterior (rollback)"
	fi
	install -m 755 "$1" "$BIN.nuevo"
	mv -f "$BIN.nuevo" "$BIN"
}

if [ -n "$LOCAL_BIN" ]; then
	[ -x "$LOCAL_BIN" ] || die "$LOCAL_BIN no es ejecutable"
	info "instalando binario local $LOCAL_BIN"
	install_bin "$LOCAL_BIN"
elif [ "$FROM_SOURCE" = 1 ]; then
	command -v cargo >/dev/null 2>&1 ||
		die "cargo no encontrado: instala Rust con https://rustup.rs (>= 1.88)"
	command -v git >/dev/null 2>&1 || die "git no encontrado"
	info "compilando desde $REPO ($BRANCH)"
	git clone -q --depth 1 -b "$BRANCH" "https://github.com/$REPO.git" "$TMP/src"
	(cd "$TMP/src" && cargo build --release --locked)
	install_bin "$TMP/src/target/release/minisatip-rs"
else
	ASSET="minisatip-rs-$ARCH-linux.tar.gz"
	if [ "$VERSION" = latest ]; then
		URL="https://github.com/$REPO/releases/latest/download/$ASSET"
	else
		URL="https://github.com/$REPO/releases/download/$VERSION/$ASSET"
	fi
	info "descargando $URL"
	fetch "$URL" "$TMP/$ASSET" ||
		die "no hay binario para $ARCH en el release; usa --source (compila con cargo)"
	if fetch "$URL.sha256" "$TMP/$ASSET.sha256" 2>/dev/null; then
		(cd "$TMP" && sha256sum -c "$ASSET.sha256" >/dev/null) || die "suma SHA-256 incorrecta"
		info "SHA-256 verificada"
	fi
	tar -xzf "$TMP/$ASSET" -C "$TMP"
	install_bin "$TMP/minisatip-rs"
fi
info "instalado: $("$BIN" --version)"

# ------------------------------------------------------------------ usuario
if ! id minisatip >/dev/null 2>&1; then
	info "creando usuario de sistema 'minisatip'"
	useradd --system --no-create-home --home-dir /nonexistent \
		--shell /usr/sbin/nologin minisatip 2>/dev/null ||
		adduser --system --no-create-home --disabled-login minisatip
fi
mkdir -p /var/cache/minisatip-rs
chown minisatip /var/cache/minisatip-rs

# ------------------------------------------------------------------ sysctl
if [ "$MODE" = replica ]; then
	info "buffers de red de 32 MB ($SYSCTL)"
	cat >"$SYSCTL" <<'EOF'
# minisatip-rs réplica: buffers de red para varios tuners (~55 Mbit/s c/u).
net.core.rmem_max = 33554432
net.core.wmem_max = 33554432
net.core.rmem_default = 33554432
net.core.wmem_default = 33554432
net.core.netdev_max_backlog = 5000
EOF
	sysctl -q -p "$SYSCTL" || true
fi

# ------------------------------------------------------------------ opciones
if [ "$MODE" = casa ]; then
	ARGS="-y $RTSP_PORT -x $HTTP_PORT -I ${NAME:-minisatip-rs}"
else
	ARGS="-N$SERVERS -y $RTSP_PORT -x $HTTP_PORT -I ${NAME:-nube}"
	[ "$TCP" = 1 ] && ARGS="$ARGS --satip-tcp"
fi
[ -n "$EXTRA" ] && ARGS="$ARGS $EXTRA"

[ -f "$DEFAULTS" ] && cp -p "$DEFAULTS" "$DEFAULTS.anterior"
cat >"$DEFAULTS" <<EOF
# Opciones de minisatip-rs (modo $MODE). Tras editar:
#   sudo systemctl restart minisatip-rs
# Todas las opciones: minisatip-rs --help
MINISATIP_ARGS="$ARGS"
EOF
info "opciones ($DEFAULTS): $ARGS"

# ------------------------------------------------------------------ systemd
[ -f "$UNIT" ] && cp -p "$UNIT" "$UNIT.anterior"
GROUPS_LINE=""
[ "$MODE" = casa ] && GROUPS_LINE="SupplementaryGroups=video"
cat >"$UNIT" <<EOF
[Unit]
Description=minisatip-rs SAT>IP server ($MODE)
Documentation=https://github.com/$REPO
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=minisatip
$GROUPS_LINE
EnvironmentFile=$DEFAULTS
ExecStart=$BIN -f -z /var/cache/minisatip-rs \$MINISATIP_ARGS
Restart=always
RestartSec=3
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=true
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
EOF

for svc in $DISABLE; do
	info "deteniendo y deshabilitando $svc (se conserva para rollback)"
	systemctl disable --now "$svc" 2>/dev/null || echo "   ($svc no existe, se ignora)"
done

# ------------------------------------------------------------------ firewall
if [ -n "$UFW_FROM" ]; then
	if command -v ufw >/dev/null 2>&1; then
		info "ufw: $RTSP_PORT/tcp y $HTTP_PORT/tcp solo desde $UFW_FROM"
		ufw allow from "$UFW_FROM" to any port "$RTSP_PORT" proto tcp
		ufw allow from "$UFW_FROM" to any port "$HTTP_PORT" proto tcp
	else
		echo "   ufw no está instalado: abre $RTSP_PORT/tcp y $HTTP_PORT/tcp a mano"
	fi
fi

systemctl daemon-reload
systemctl enable minisatip-rs >/dev/null 2>&1
if [ "$NO_START" = 0 ]; then
	systemctl restart minisatip-rs
	sleep 4
	if ! systemctl is-active --quiet minisatip-rs; then
		echo "El servicio no arrancó. Revisa: journalctl -u minisatip-rs -n 50" >&2
		echo "¿Puerto $RTSP_PORT ocupado por otro servidor? Usa --disable SERVICIO" >&2
		exit 1
	fi
	info "minisatip-rs activo"
	if command -v curl >/dev/null 2>&1; then
		CAPS="$(curl -fsS --max-time 5 "http://127.0.0.1:$HTTP_PORT/desc.xml" 2>/dev/null |
			sed -n 's/.*X_SATIPCAP[^>]*>\([^<]*\)<.*/\1/p')" || CAPS=""
		[ -n "$CAPS" ] && info "tuners anunciados: $CAPS"
	fi
fi

cat <<EOF

Listo. Comandos útiles:
  journalctl -u minisatip-rs -f                    # registro en vivo
  curl http://127.0.0.1:$HTTP_PORT/state.json      # tuners y clientes
  sudo nano $DEFAULTS && sudo systemctl restart minisatip-rs

Rollback:
  sudo systemctl disable --now minisatip-rs
  sudo cp $BIN.anterior $BIN                       # si había versión anterior
EOF
[ -n "$DISABLE" ] && echo "  sudo systemctl enable --now$DISABLE    # volver al servidor anterior"
exit 0
