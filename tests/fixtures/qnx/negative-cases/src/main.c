#include <fcntl.h>
#include <stdlib.h>
#include <sys/neutrino.h>
#include <unistd.h>

#include "../include/variant_msg.h"

/* The connection comes from the caller, so its path is unknown here. */
static void forward(int coid)
{
    variant_msg_t msg = { 0 };
    MsgSend(coid, &msg, sizeof(msg), NULL, 0);
}

int main(void)
{
    int passwd = open("/etc/passwd", O_RDONLY);
    int raw = open("/dev/sensor/raw", O_RDONLY);
    int relative = open("sensor", O_RDONLY);
    int remote = open("/net/node2/dev/sensor", O_RDONLY);

    forward(passwd);
    close(remote);
    close(relative);
    close(raw);
    close(passwd);
    return EXIT_SUCCESS;
}
