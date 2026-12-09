# Run with a known locale and executable search path on the remote host.
export LC_ALL=C PATH=/usr/sbin:/usr/bin:/sbin:/bin
privileged() {
    if [ "$(id -u)" = 0 ]; then
        "$@"
    else
        sudo -n -- "$@"
    fi
}
section() {
    printf '\n__CONXOL_FIREWALL_BEGIN_%s__\n' "$1"
    name=$1
    shift
    if command -v "$1" >/dev/null 2>&1; then
        {
            message=$(privileged "$@" 2>&1 1>&3)
            result=$?
        } 3>&1
        case "$message" in
            *'sudo: a password is required'*) printf '\n__CONXOL_FIREWALL_SUDO_REQUIRED__\n' ;;
        esac
    else
        result=127
    fi
    printf '\n__CONXOL_FIREWALL_END_%s_%s__\n' "$name" "$result"
}
section ufw ufw status verbose
section nft nft -j -a -n list ruleset
section iptables iptables-save -c
section ip6tables ip6tables-save -c
section iptablesNft iptables-nft-save -c
section ip6tablesNft ip6tables-nft-save -c
section iptablesLegacy iptables-legacy-save -c
section ip6tablesLegacy ip6tables-legacy-save -c
section ufwAdded ufw show added
if command -v ufw >/dev/null 2>&1; then
    section ufwIpv6 grep -E '^IPV6=(yes|no)$' /etc/default/ufw
else
    printf '\n__CONXOL_FIREWALL_BEGIN_ufwIpv6__\n\n__CONXOL_FIREWALL_END_ufwIpv6_127__\n'
fi
if [ "${CONXOL_FIREWALL_CAPTURE:-0}" = 1 ]; then
    startup_file() {
        if privileged test -f "$2" && privileged test ! -L "$2"; then
            section "$1" cat -- "$2"
        else
            printf '\n__CONXOL_FIREWALL_BEGIN_%s__\n\n__CONXOL_FIREWALL_END_%s_127__\n' "$1" "$1"
        fi
    }
    startup_file nftStartup /etc/nftables.conf
    startup_file ufwStartup /etc/ufw/ufw.conf
    startup_file ufwDefaults /etc/default/ufw
    startup_file ufwBefore /etc/ufw/before.rules
    startup_file ufwBefore6 /etc/ufw/before6.rules
    startup_file ufwUser /etc/ufw/user.rules
    startup_file ufwUser6 /etc/ufw/user6.rules
    startup_file ufwAfter /etc/ufw/after.rules
    startup_file ufwAfter6 /etc/ufw/after6.rules
    startup_file iptablesStartup /etc/iptables/rules.v4
    startup_file ip6tablesStartup /etc/iptables/rules.v6
fi
