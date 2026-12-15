#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/neutrino.h>
#include <unistd.h>

#include "sensor_msg.h"

int main(void)
{
    sensor_msg_t msg = { .hdr = { .type = SENSOR_MSG_TYPE }, .value = 42 };
    int fd = open("/dev/sensor", O_RDWR);

    if (fd == -1) {
        perror("open");
        return EXIT_FAILURE;
    }
    if (MsgSend(fd, &msg, sizeof(msg),
                NULL, 0) == -1) {
        perror("MsgSend");
    }
    close(fd);
    return EXIT_SUCCESS;
}
