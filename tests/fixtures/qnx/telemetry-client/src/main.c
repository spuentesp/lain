#include <fcntl.h>
#include <stdlib.h>
#include <sys/dispatch.h>
#include <sys/neutrino.h>
#include <unistd.h>

#include "../include/telemetry_msg.h"

static void report(void)
{
    sensor_msg_t msg;
    int coid = name_open("brake", 0);

    msg.hdr.type = 2;
    msg.value = 7;
    MsgSend(coid, &msg, sizeof(msg), NULL, 0);
    name_close(coid);
}

int main(int argc, char **argv)
{
    if (argc > 1) {
        int fd = open(argv[1], O_RDONLY);
        close(fd);
    }
    report();
    return EXIT_SUCCESS;
}
