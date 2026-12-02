// Match the open file to the vnode backing page zero of dyld's main Mach-O image.
// A path alone can identify an app update installed after this process started.
#include <fcntl.h>
#include <libproc.h>
#include <mach-o/dyld.h>
#include <stdint.h>
#include <sys/proc_info.h>
#include <sys/stat.h>
#include <unistd.h>

int devworks_open_running_image(void) {
    uintptr_t header = (uintptr_t)_dyld_get_image_header(0);
    struct proc_regionwithpathinfo region = {0};
    if (!header || proc_pidinfo(getpid(), PROC_PIDREGIONPATHINFO, header, &region,
                                sizeof(region)) != sizeof(region) ||
        region.prp_prinfo.pri_address > header ||
        header - region.prp_prinfo.pri_address >= region.prp_prinfo.pri_size) {
        return -1;
    }
    int fd = open(region.prp_vip.vip_path, O_RDONLY | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW);
    if (fd < 0) return -1;
    struct stat file;
    struct vinfo_stat vnode = region.prp_vip.vip_vi.vi_stat;
    if (fstat(fd, &file) || !S_ISREG(file.st_mode) ||
        (uint32_t)file.st_dev != vnode.vst_dev || file.st_ino != vnode.vst_ino) {
        close(fd);
        return -1;
    }
    return fd;
}
