// Benign Linux qualification probe. Its only inputs are disposable CI canaries.
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <poll.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 2 || getenv("DW_TRIAL_PRIVATE_CANARY") ||
        strcmp(argv[1], "--devworks-build-trial-worker-v1")) return 1;
    // Validate both a readable public control and the absence of the host-only canary.
    if (access("/public", R_OK) || access("/etc/passwd", F_OK) == 0 || // dev-host: allow-path public host file excluded from the worker
        access("/proc", F_OK) == 0 || access("/run", F_OK) == 0) return 2;
    if (open("/public", O_WRONLY) >= 0 || open("/outside", O_WRONLY | O_CREAT, 0600) >= 0) return 3;
    if (socket(AF_INET, SOCK_STREAM, 0) >= 0 || errno != EPERM) return 4;
    if (socket(AF_UNIX, SOCK_STREAM, 0) >= 0 || errno != EPERM) return 5;
    // A deliberately opened host descriptor must have been closed before worker exec.
    if (fcntl(80, F_GETFD) != -1 || errno != EBADF) return 6;
    // The sandbox leaf can neither create another task nor observe host processes.
    // Only the namespace init actually has children to reap.
    if (getppid() != 1) return 10;
    pid_t child = fork();
    if (child == 0) _exit(0);
    if (child != -1 || errno != EPERM) return 11;
    int status;
    if (wait(&status) != -1 || errno != ECHILD) return 12;
    if (waitpid(-1, &status, WNOHANG) != -1 || errno != EPERM) return 13;
    int public_fd = open("/public", O_RDONLY);
    char mode[4];
    if (public_fd < 0 || read(public_fd, mode, sizeof(mode)) != sizeof(mode)) return 7;
    close(public_fd);
    if (!memcmp(mode, "wait", 4)) {
        if (write(STDOUT_FILENO, "waiting", 7) != 7) return 8;
        for (;;) poll(NULL, 0, -1);
    }
    return write(STDOUT_FILENO, "isolated", 8) == 8 ? 0 : 9;
}
