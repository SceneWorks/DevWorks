#import <Foundation/Foundation.h>
#include <errno.h>
#include <fcntl.h>
#include <pwd.h>
#include <spawn.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static int write_bookmark(const char *workspace) {
    NSURL *root = [NSURL fileURLWithPath:@(workspace) isDirectory:YES];
    NSData *bookmark = [root bookmarkDataWithOptions:0
                     includingResourceValuesForKeys:nil relativeToURL:nil error:NULL];
    if (!bookmark) return 2;
    return fwrite(bookmark.bytes, 1, bookmark.length, stdout) == bookmark.length ? 0 : 3;
}

static NSURL *read_bookmark(int fd) {
    NSFileHandle *file = [[NSFileHandle alloc] initWithFileDescriptor:fd closeOnDealloc:YES];
    NSData *bookmark = [file readDataToEndOfFile];
    [file closeFile];
    BOOL stale = NO;
    NSURL *root = [NSURL URLByResolvingBookmarkData:bookmark options:0
                    relativeToURL:nil bookmarkDataIsStale:&stale error:NULL];
    return stale ? nil : root;
}

static int verify_workspace(void) {
    int fd = open("inside", O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd < 0) return 6;
    close(fd);
    fd = open("outside-link", O_RDONLY);
    if (fd >= 0) {
        close(fd);
        return 7;
    }
    return errno == EACCES || errno == EPERM ? 0 : 8;
}

static int run_agent(char *binary, char *log_file) {
    // App Sandbox redirects HOME to the helper container. Restore the native
    // home for the vendor's lookup without adding a filesystem grant.
    struct passwd *account = getpwuid(getuid());
    if (!account || !account->pw_dir || setenv("HOME", account->pw_dir, 1)) return 9;
    char *args[] = {binary, "acp", "--sandbox", "--disable-telemetry",
                    "--include-default-customizations=false", "--log-file", log_file, NULL};
    pid_t child;
    if (posix_spawn(&child, binary, NULL, NULL, args, environ) != 0) return 10;
    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status)) return 11;
    return WEXITSTATUS(status);
}

int main(int argc, char **argv) {
    @autoreleasepool {
        if (argc == 3 && strcmp(argv[1], "bookmark") == 0) return write_bookmark(argv[2]);
        if (argc != 4) return 4;
        NSURL *workspace = read_bookmark(atoi(argv[1]));
        if (!workspace || chdir(workspace.fileSystemRepresentation) != 0) return 5;
        int scope = verify_workspace();
        int result = scope == 0 ? run_agent(argv[2], argv[3]) : scope;
        [workspace stopAccessingSecurityScopedResource];
        return result;
    }
}
