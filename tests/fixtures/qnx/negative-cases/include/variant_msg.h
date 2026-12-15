#ifndef VARIANT_MSG_H
#define VARIANT_MSG_H

typedef struct {
    int type;
#ifdef WITH_CHECKSUM
    int checksum;
#endif
    int value;
} variant_msg_t;

#endif
