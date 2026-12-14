#ifndef TELEMETRY_MSG_H
#define TELEMETRY_MSG_H

#include <stdint.h>

/* A private copy of sensor_msg_t. It does not follow msg-contracts. */
typedef struct sensor_msg {
    struct {
        uint16_t type;
        uint16_t subtype;
    } hdr;
    uint32_t value;
} sensor_msg_t;

#endif
