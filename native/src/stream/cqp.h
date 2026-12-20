/* Shared leaky-bucket CQP rate controller for encoders that accept per-frame QP (VA-API and VideoToolbox). */
#ifndef CQP_H
#define CQP_H

#include <stdint.h>

#define CQP_MOST_QP 51
#define CQP_QP_STEP 1.12246 /* 2^(1/6): six QP steps roughly halve frame size */
#define CQP_MOST_FALL 2

struct cqp_state {
    int kbps, buffer_kbits, quality;
    int last_qp, last_bits;
    double allowance;
};

static inline void cqp_init(struct cqp_state *c, int kbps, int buffer_kbits, int quality)
{
    c->kbps = kbps;
    c->buffer_kbits = buffer_kbits;
    c->quality = quality;
    c->last_qp = quality;
    c->last_bits = 0;
    c->allowance = buffer_kbits * 1000.0;
}

static inline void cqp_set_rate(struct cqp_state *c, int kbps, int buffer_kbits, int quality)
{
    c->kbps = kbps;
    c->buffer_kbits = buffer_kbits;
    c->quality = quality;
    double max_buf = buffer_kbits * 1000.0;
    if (c->allowance > max_buf)
        c->allowance = max_buf;
}

static inline double cqp_begin_frame(struct cqp_state *c, int fps)
{
    double buffer = c->buffer_kbits * 1000.0;
    double share = c->kbps * 1000.0 / (fps > 0 ? fps : 60);
    c->allowance = c->allowance + share < buffer ? c->allowance + share : buffer;
    return share;
}

static inline int cqp_choose_qp(const struct cqp_state *c, double share, int poor_qp)
{
    if (!c->last_bits)
        return c->quality;
    int qp = c->quality;
    double budget = c->allowance > share * 0.5 ? c->allowance : share * 0.5;
    double predicted = c->last_bits;
    for (int step = qp; step < c->last_qp; step++)
        predicted *= CQP_QP_STEP;
    for (int step = c->last_qp; step < qp; step++)
        predicted /= CQP_QP_STEP;
    while (qp < CQP_MOST_QP && predicted > budget) {
        qp++;
        predicted /= CQP_QP_STEP;
    }
    int fall = c->last_qp > poor_qp && c->allowance >= share ? 6 : CQP_MOST_FALL;
    return qp < c->last_qp - fall ? c->last_qp - fall : qp;
}

static inline int cqp_overshoot_qp(const struct cqp_state *c, double share, int qp, int size_bytes)
{
    double allowed = c->allowance > share ? c->allowance : share;
    if (size_bytes <= 0 || size_bytes * 8.0 <= 2.0 * allowed || qp >= CQP_MOST_QP)
        return qp;
    for (double over = size_bytes * 8.0 / allowed; over > 1.0 && qp < CQP_MOST_QP; over /= CQP_QP_STEP)
        qp++;
    return qp;
}

static inline void cqp_finish_frame(struct cqp_state *c, int qp, int size_bytes)
{
    c->last_qp = qp;
    c->last_bits = size_bytes * 8;
    c->allowance -= size_bytes * 8.0;
}

#endif
