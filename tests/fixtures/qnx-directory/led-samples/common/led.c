#include <fcntl.h>
#include <sys/led.h>
#include <sys/neutrino.h>

static int led_fd = -1;

static int led_connect(void)
{
    if (led_fd == -1) {
        led_fd = open("/dev/led/msg", O_RDWR);
    }
    return led_fd == -1;
}

static int led_send(void *buffer, size_t size)
{
    return MsgSend(led_fd, buffer, size, NULL, 0);
}

int led_on(unsigned pin)
{
    led_msg_t msg = { .pin = pin, .value = 1 };

    return led_connect() || led_send(&msg, sizeof(msg));
}
