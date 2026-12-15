#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/dispatch.h>
#include <sys/iofunc.h>
#include <sys/resmgr.h>

#include "sensor_msg.h"

#define SENSOR_PATH "/dev/sensor"

static resmgr_connect_funcs_t connect_funcs;
static resmgr_io_funcs_t io_funcs;
static iofunc_attr_t attr;

static void *serve_brake(void *arg)
{
    name_attach_t *brake = name_attach(NULL, "brake", 0);
    sensor_msg_t msg;

    (void)arg;
    if (brake == NULL) {
        perror("name_attach");
        exit(EXIT_FAILURE);
    }
    for (;;) {
        rcvid_t rcvid = MsgReceive(brake->chid, &msg, sizeof(msg), NULL);
        if (rcvid > 0) {
            printf("brake: type=%u value=%u\n", msg.hdr.type, (unsigned)msg.value);
            MsgReply(rcvid, EOK, NULL, 0);
        }
    }
    return NULL;
}

/* Messages that are not POSIX I/O calls arrive here. */
static int sensor_message(message_context_t *ctp, int code, unsigned flags, void *handle)
{
    sensor_msg_t const *msg = (sensor_msg_t const *)ctp->msg;

    (void)flags;
    (void)handle;
    printf("sensor: type=%d value=%u\n", code, (unsigned)msg->value);
    MsgReply(ctp->rcvid, EOK, NULL, 0);
    return 0;
}

int main(void)
{
    resmgr_attr_t resmgr_attr;
    dispatch_t *dpp = dispatch_create();
    dispatch_context_t *ctp;

    memset(&resmgr_attr, 0, sizeof(resmgr_attr));
    iofunc_func_init(_RESMGR_CONNECT_NFUNCS, &connect_funcs,
                     _RESMGR_IO_NFUNCS, &io_funcs);
    iofunc_attr_init(&attr, S_IFNAM | 0666, NULL, NULL);

    if (resmgr_attach(dpp, &resmgr_attr,
                      SENSOR_PATH, _FTYPE_ANY, 0,
                      &connect_funcs, &io_funcs, &attr) == -1) {
        perror("resmgr_attach");
        return EXIT_FAILURE;
    }
    if (message_attach(dpp, NULL, SENSOR_MSG_TYPE, SENSOR_MSG_TYPE,
                       sensor_message, NULL) == -1) {
        perror("message_attach");
        return EXIT_FAILURE;
    }
    pthread_create(NULL, NULL, serve_brake, NULL);
    for (ctp = dispatch_context_alloc(dpp);
         ctp != NULL && (ctp = dispatch_block(ctp)) != NULL;) {
        dispatch_handler(ctp);
    }
    return EXIT_FAILURE;
}
