/* Per-user libproc sampling. Emit process identities and peer counts, never addresses. */
#include <arpa/inet.h>
#include <errno.h>
#include <libproc.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/proc_info.h>
#include <unistd.h>

#define MAX_PROCESSES 256
#define MAX_FDS 65536

static int peer_type(const struct socket_info *socket) {
    if (socket->soi_family != AF_INET && socket->soi_family != AF_INET6) return 0;
    const struct in_sockinfo *info;
    switch (socket->soi_kind) {
        case SOCKINFO_TCP: info = &socket->soi_proto.pri_tcp.tcpsi_ini; break;
        case SOCKINFO_IN: info = &socket->soi_proto.pri_in; break;
        default: return -1;
    }
    if (!info->insi_fport) return 0;
    const struct in_addr *ipv4 = &info->insi_faddr.ina_46.i46a_addr4;
    if (socket->soi_family == AF_INET || IN6_IS_ADDR_V4MAPPED(&info->insi_faddr.ina_6)) {
        return (ntohl(ipv4->s_addr) >> 24) == 127 ? 1 : 2;
    }
    return IN6_IS_ADDR_LOOPBACK(&info->insi_faddr.ina_6) ? 1 : 2;
}

static bool observe(pid_t pid, bool comma) {
    struct proc_bsdinfo identity;
    if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &identity, sizeof(identity)) != sizeof(identity)) return false;
    const int width = sizeof(struct proc_fdinfo);
    int estimate = proc_pidinfo(pid, PROC_PIDLISTFDS, 0, NULL, 0);
    if (estimate <= 0 || estimate / width > MAX_FDS - 32) return false;
    int available = estimate + 32 * width;
    struct proc_fdinfo *files = malloc((size_t)available);
    if (!files) return false;
    int length = proc_pidinfo(pid, PROC_PIDLISTFDS, 0, files, available);
    if (length <= 0 || length >= available || length % width) {
        free(files);
        return false;
    }
    int peers[3] = {0};
    for (int index = 0; index < length / width; ++index) {
        if (files[index].proc_fdtype != PROX_FDTYPE_SOCKET) continue;
        struct socket_fdinfo socket;
        int size = proc_pidfdinfo(pid, files[index].proc_fd, PROC_PIDFDSOCKETINFO, &socket, sizeof(socket));
        if (size != sizeof(socket)) {
            free(files);
            return false;
        }
        int peer = peer_type(&socket.psi);
        if (peer < 0) {
            free(files);
            return false;
        }
        ++peers[peer];
    }
    free(files);
    printf("%s{\"pid\":%d,\"birthSeconds\":%llu,\"birthUseconds\":%llu,"
           "\"loopbackPeerSockets\":%d,\"nonLoopbackPeerSockets\":%d}", comma ? "," : "", pid,
           (unsigned long long)identity.pbi_start_tvsec, (unsigned long long)identity.pbi_start_tvusec,
           peers[1], peers[2]);
    return true;
}

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    char *end = NULL;
    errno = 0;
    long input = strtol(argv[1], &end, 10);
    if (errno || !end || *end || input < 2 || input > INT32_MAX) return 2;
    pid_t root = (pid_t)input;
    char path[PROC_PIDPATHINFO_MAXSIZE];
    if (proc_pidpath(root, path, sizeof(path)) <= 0 || strcmp(path, argv[2]) != 0) return 3;
    pid_t pids[MAX_PROCESSES] = {root};
    int count = 1;
    printf("{\"processes\":[");
    for (int index = 0; index < count; ++index) {
        pid_t children[MAX_PROCESSES];
        int child_count = proc_listchildpids(pids[index], children, sizeof(children));
        if (child_count < 0 || child_count >= MAX_PROCESSES || count + child_count > MAX_PROCESSES) return 4;
        for (int offset = 0; offset < child_count; ++offset) pids[count++] = children[offset];
        if (!observe(pids[index], index != 0)) return 4;
    }
    puts("]}");
    return 0;
}
