#ifndef LED_H
#define LED_H

#include <sys/iomsg.h>

typedef struct {
    struct _io_msg hdr;
    unsigned pin;
    unsigned value;
} led_msg_t;

#endif
