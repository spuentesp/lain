#include <stdio.h>
#include <unistd.h>
#include <sys/dispatch.h>
#include <sys/iofunc.h>
#include <sys/led.h>

static resmgr_connect_funcs_t connect_funcs;
static resmgr_io_funcs_t io_funcs;
static iofunc_attr_t attr;

int main(int argc, char **argv)
{
    char const *mount = "/dev/led";
    dispatch_t *dispatch = dispatch_create();

    if (getopt(argc, argv, "m:") == 'm') {
        mount = optarg;
    }
    if (resmgr_attach(dispatch, NULL, mount, _FTYPE_ANY, _RESMGR_FLAG_DIR,
                      &connect_funcs, &io_funcs, &attr) == -1) {
        perror("resmgr_attach");
        return 1;
    }
    return 0;
}
