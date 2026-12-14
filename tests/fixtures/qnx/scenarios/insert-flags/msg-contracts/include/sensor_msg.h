#ifndef SENSOR_MSG_H
#define SENSOR_MSG_H

#include <stdint.h>

/* Above _IO_MAX, so it is not taken for a POSIX I/O message. */
#define SENSOR_MSG_TYPE 0x200

/* The layout is the contract: MsgSend copies these bytes as they are. */
typedef struct sensor_msg {
    struct {
        uint16_t type;
        uint16_t subtype;
    } hdr;
    uint32_t flags;
    uint32_t value;
} sensor_msg_t;

#endif
