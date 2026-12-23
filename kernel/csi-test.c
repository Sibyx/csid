// SPDX-License-Identifier: GPL-2.0-only
/*
 * Test of the nl80211 CSI interface on two mac80211_hwsim radios.
 *
 * Runs as init of a virtual machine (run-qemu.sh). wlan0 sends numbered
 * frames, wlan1 reports CSI. Raw netlink only, so it links statically and also
 * serves as the smallest example of a reader.
 */
#include <errno.h>
#include <fcntl.h>
#include <linux/genetlink.h>
#include <linux/if_packet.h>
#include <linux/nl80211.h>
#include <linux/rtnetlink.h>
#include <net/ethernet.h>
#include <net/if.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int family, passed, failed;

static void check(int ok, const char *fmt, ...)
{
	va_list ap;

	va_start(ap, fmt);
	printf("%s ", ok ? "PASS" : "FAIL");
	vprintf(fmt, ap);
	printf("\n");
	va_end(ap);
	if (ok)
		passed++;
	else
		failed++;
}

/* ---- netlink ---- */

struct msg {
	struct nlmsghdr n;
	struct genlmsghdr g;
	char buf[1024];
};

static void *put(struct msg *m, int type, const void *data, int len)
{
	struct nlattr *a = (void *)((char *)m + NLMSG_ALIGN(m->n.nlmsg_len));

	a->nla_type = type;
	a->nla_len = NLA_HDRLEN + len;
	if (len)
		memcpy((char *)a + NLA_HDRLEN, data, len);
	m->n.nlmsg_len = NLMSG_ALIGN(m->n.nlmsg_len) + NLA_ALIGN(a->nla_len);
	return a;
}

static void put32(struct msg *m, int type, uint32_t v)
{
	put(m, type, &v, 4);
}

static void end(struct msg *m, struct nlattr *nest)
{
	nest->nla_len = (char *)m + m->n.nlmsg_len - (char *)nest;
}

static struct msg new_msg(int fam, int cmd)
{
	static uint32_t seq;
	struct msg m = {
		.n = { .nlmsg_len = NLMSG_LENGTH(GENL_HDRLEN),
		       .nlmsg_type = fam,
		       .nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK,
		       .nlmsg_seq = ++seq },
		.g = { .cmd = cmd },
	};
	return m;
}

static void parse(struct nlattr **tb, int max, void *data, int len)
{
	struct nlattr *a = data;

	memset(tb, 0, sizeof(*tb) * (max + 1));
	while (len >= NLA_HDRLEN && a->nla_len >= NLA_HDRLEN &&
	       a->nla_len <= len) {
		int type = a->nla_type & NLA_TYPE_MASK;

		if (type <= max)
			tb[type] = a;
		len -= NLA_ALIGN(a->nla_len);
		a = (void *)((char *)a + NLA_ALIGN(a->nla_len));
	}
}

#define DATA(a) ((void *)((char *)(a) + NLA_HDRLEN))
#define LEN(a) ((a)->nla_len - NLA_HDRLEN)

static uint64_t get64(struct nlattr *a)
{
	uint64_t v = ~0ull;

	if (a)
		memcpy(&v, DATA(a), 8);
	return v;
}

static int nl_open(int proto)
{
	int one = 1, fd = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, proto);
	struct sockaddr_nl sa = { .nl_family = AF_NETLINK };

	bind(fd, (void *)&sa, sizeof(sa));
	setsockopt(fd, SOL_NETLINK, NETLINK_EXT_ACK, &one, sizeof(one));
	setsockopt(fd, SOL_NETLINK, NETLINK_CAP_ACK, &one, sizeof(one));
	return fd;
}

struct stats {
	uint64_t reported, incomplete, no_memory, full, delivered;
};

/* what one socket has seen */
struct reader {
	int fd;
	uint64_t cookie, ack_cookie, records, next_seq, gaps, bad, foreign;
	int enobufs, complete, got_stats;
	struct stats stats;
	uint8_t only[6];
};

static int stats_sum_ok(struct stats *s)
{
	return s->reported == s->incomplete + s->no_memory + s->full +
			      s->delivered;
}

static void take_stats(struct reader *r, struct nlattr *nest)
{
	struct nlattr *t[NL80211_CSI_STATS_ATTR_MAX + 1];

	parse(t, NL80211_CSI_STATS_ATTR_MAX, DATA(nest), LEN(nest));
	r->stats.reported = get64(t[NL80211_CSI_STATS_ATTR_REPORTED]);
	r->stats.incomplete = get64(t[NL80211_CSI_STATS_ATTR_INCOMPLETE]);
	r->stats.no_memory = get64(t[NL80211_CSI_STATS_ATTR_NO_MEMORY]);
	r->stats.full = get64(t[NL80211_CSI_STATS_ATTR_RECEIVER_FULL]);
	r->stats.delivered = get64(t[NL80211_CSI_STATS_ATTR_DELIVERED]);
	r->got_stats = 1;
}

static void take_record(struct reader *r, struct nlattr **tb)
{
	struct nlattr *t[NL80211_CSI_REC_ATTR_MAX + 1];
	struct nlattr *rec = tb[NL80211_ATTR_CSI_RECORD];
	int16_t *iq, *tones;
	int rx, tx, k, n = 0;
	uint64_t seq;

	parse(t, NL80211_CSI_REC_ATTR_MAX, DATA(rec), LEN(rec));
	r->records++;
	r->cookie = get64(tb[NL80211_ATTR_COOKIE]);
	seq = get64(t[NL80211_CSI_REC_ATTR_SEQ]);
	if (seq < r->next_seq)
		r->bad++;
	else
		r->gaps += seq - r->next_seq;
	r->next_seq = seq + 1;

	if (!t[NL80211_CSI_REC_ATTR_DATA] ||
	    LEN(t[NL80211_CSI_REC_ATTR_DATA]) != 2 * 2 * 52 * 4 ||
	    !t[NL80211_CSI_REC_ATTR_TONE_INDEX] ||
	    LEN(t[NL80211_CSI_REC_ATTR_TONE_INDEX]) != 52 * 2 ||
	    !t[NL80211_CSI_REC_ATTR_TX_ADDR] ||
	    !t[NL80211_CSI_REC_ATTR_RSSI] || !t[NL80211_CSI_REC_ATTR_RATE] ||
	    !t[NL80211_CSI_REC_ATTR_FREQ] ||
	    *(uint32_t *)DATA(t[NL80211_CSI_REC_ATTR_FREQ]) != 2412 ||
	    t[NL80211_CSI_REC_ATTR_GAIN] /* the radio reports none */) {
		r->bad++;
		return;
	}
	iq = DATA(t[NL80211_CSI_REC_ATTR_DATA]);
	for (rx = 0; rx < 2; rx++)
		for (tx = 0; tx < 2; tx++)
			for (k = 0; k < 52; k++, n += 2)
				if (iq[n] != 1000 * (rx + 1) + k ||
				    iq[n + 1] != -1000 * (tx + 1) - k) {
					r->bad++;
					return;
				}
	tones = DATA(t[NL80211_CSI_REC_ATTR_TONE_INDEX]);
	if (tones[0] != -26 || tones[25] != -1 || tones[26] != 1 ||
	    tones[51] != 26)
		r->bad++;
	if (memcmp(r->only, "\0\0\0\0\0", 6) &&
	    memcmp(r->only, DATA(t[NL80211_CSI_REC_ATTR_TX_ADDR]), 6))
		r->foreign++;
}

/* Read until @wait_ms pass in silence. Returns the last ACK error, or 1. */
static int drain(struct reader *r, int wait_ms, uint32_t want_ack)
{
	static char buf[65536];
	struct pollfd p = { .fd = r->fd, .events = POLLIN };
	int ret = 1;

	while (poll(&p, 1, wait_ms) > 0) {
		int len = recv(r->fd, buf, sizeof(buf), 0);
		struct nlmsghdr *n = (void *)buf;

		if (len < 0) {
			if (errno == ENOBUFS)
				r->enobufs++;
			else if (errno != EINTR)
				return -errno;
			continue;
		}
		for (; NLMSG_OK(n, len); n = NLMSG_NEXT(n, len)) {
			struct genlmsghdr *g = NLMSG_DATA(n);
			struct nlattr *tb[NL80211_ATTR_MAX + 1];

			if (n->nlmsg_type == NLMSG_ERROR) {
				struct nlmsgerr *e = NLMSG_DATA(n);
				struct nlattr *t[NLMSGERR_ATTR_MAX + 1];

				if (want_ack && n->nlmsg_seq != want_ack)
					continue;
				ret = e->error;
				parse(t, NLMSGERR_ATTR_MAX, e + 1,
				      n->nlmsg_len - NLMSG_LENGTH(sizeof(*e)));
				if (n->nlmsg_flags & NLM_F_ACK_TLVS &&
				    t[NLMSGERR_ATTR_COOKIE])
					memcpy(&r->ack_cookie,
					       DATA(t[NLMSGERR_ATTR_COOKIE]), 8);
				if (want_ack)
					return ret;
				continue;
			}
			if (n->nlmsg_type != family)
				continue;
			parse(tb, NL80211_ATTR_MAX, (char *)g + GENL_HDRLEN,
			      n->nlmsg_len - NLMSG_LENGTH(GENL_HDRLEN));
			if (g->cmd == NL80211_CMD_CSI_RESULT)
				take_record(r, tb);
			if (g->cmd == NL80211_CMD_CSI_COMPLETE)
				r->complete++;
			if (tb[NL80211_ATTR_CSI_STATS])
				take_stats(r, tb[NL80211_ATTR_CSI_STATS]);
		}
	}
	return ret;
}

static int call(struct reader *r, struct msg *m)
{
	if (send(r->fd, m, m->n.nlmsg_len, 0) < 0)
		return -errno;
	return drain(r, 1000, m->n.nlmsg_seq);
}

static int iface(const char *name, int type)
{
	struct reader r = { .fd = nl_open(NETLINK_GENERIC) };
	struct msg m = new_msg(family, NL80211_CMD_SET_INTERFACE);
	int err;

	put32(&m, NL80211_ATTR_IFINDEX, if_nametoindex(name));
	put32(&m, NL80211_ATTR_IFTYPE, type);
	err = call(&r, &m);
	close(r.fd);
	return err;
}

static int channel(const char *name, int freq)
{
	struct reader r = { .fd = nl_open(NETLINK_GENERIC) };
	struct msg m = new_msg(family, NL80211_CMD_SET_WIPHY);
	int err;

	put32(&m, NL80211_ATTR_IFINDEX, if_nametoindex(name));
	put32(&m, NL80211_ATTR_WIPHY_FREQ, freq);
	put32(&m, NL80211_ATTR_CHANNEL_WIDTH, NL80211_CHAN_WIDTH_20_NOHT);
	put32(&m, NL80211_ATTR_CENTER_FREQ1, freq);
	err = call(&r, &m);
	close(r.fd);
	return err;
}

static int updown(const char *name, int up)
{
	int err, fd = socket(AF_INET, SOCK_DGRAM, 0);
	struct ifreq ifr = {};

	strcpy(ifr.ifr_name, name);
	ioctl(fd, SIOCGIFFLAGS, &ifr);
	if (up)
		ifr.ifr_flags |= IFF_UP;
	else
		ifr.ifr_flags &= ~IFF_UP;
	err = ioctl(fd, SIOCSIFFLAGS, &ifr) ? -errno : 0;
	close(fd);
	return err;
}

static int start_on(const char *name, struct reader *r, int trigger,
		    const uint8_t *addrs, int n_addrs, int interval_us)
{
	struct msg m = new_msg(family, NL80211_CMD_CSI_START);
	struct nlattr *req, *nest;
	int i;

	put32(&m, NL80211_ATTR_IFINDEX, if_nametoindex(name));
	req = put(&m, NL80211_ATTR_CSI_REQ | NLA_F_NESTED, NULL, 0);
	if (trigger >= 0)
		put32(&m, NL80211_CSI_REQ_ATTR_TRIGGER, trigger);
	if (n_addrs) {
		nest = put(&m, NL80211_CSI_REQ_ATTR_ADDRS | NLA_F_NESTED,
			   NULL, 0);
		for (i = 0; i < n_addrs; i++)
			put(&m, i + 1, addrs + 6 * i, 6);
		end(&m, nest);
	}
	if (interval_us)
		put32(&m, NL80211_CSI_REQ_ATTR_MIN_INTERVAL, interval_us);
	end(&m, req);
	return call(r, &m);
}

static struct reader reader(int rcvbuf)
{
	struct reader r = { .fd = nl_open(NETLINK_GENERIC) };

	setsockopt(r.fd, SOL_SOCKET, SO_RCVBUFFORCE, &rcvbuf, sizeof(rcvbuf));
	return r;
}

#define BIG (32 << 20)
#define ANY NL80211_CSI_TRIGGER_RX_FRAME

/* The end of the earlier session runs in a work item, so EBUSY may pass. */
static int start_retry(struct reader *r, int *tries)
{
	int err, i;

	for (i = 0; i < 100; i++) {
		err = start_on("wlan1", r, ANY, NULL, 0, 0);
		if (err != -EBUSY)
			break;
		usleep(10000);
	}
	if (tries)
		*tries = i;
	return err;
}

static int get_stats(struct reader *r)
{
	struct msg m = new_msg(family, NL80211_CMD_CSI_STATS);
	int err;

	put32(&m, NL80211_ATTR_IFINDEX, if_nametoindex("wlan1"));
	r->got_stats = 0;
	err = call(r, &m);
	if (!err && !r->got_stats)
		drain(r, 100, 0);
	return err;
}

/* ---- transmitter ---- */

static const uint8_t src_a[6] = { 0x02, 0x4d, 0x4e, 0, 0, 1 };
static const uint8_t src_b[6] = { 0x02, 0x4d, 0x4e, 0, 0, 2 };

static int tx_open(void)
{
	struct sockaddr_ll ll = { .sll_family = AF_PACKET,
				  .sll_ifindex = if_nametoindex("wlan0") };
	int fd = socket(AF_PACKET, SOCK_RAW | SOCK_CLOEXEC, 0);

	bind(fd, (void *)&ll, sizeof(ll));
	return fd;
}

static int tx(int fd, const uint8_t *src, int n, int gap_us)
{
	/* radiotap header without a field, then a broadcast data frame */
	uint8_t f[8 + 24 + 32] = { 0, 0, 8, 0, 0, 0, 0, 0, 0x08, 0x00 };
	int i, sent = 0;

	memset(f + 12, 0xff, 6);
	memcpy(f + 18, src, 6);
	memcpy(f + 24, src, 6);
	for (i = 0; i < n; i++) {
		if (send(fd, f, sizeof(f), 0) == sizeof(f))
			sent++;
		if (gap_us)
			usleep(gap_us);
	}
	return sent;
}

static void hwsim_file(const char *name, const char *val)
{
	char path[128];
	int fd;

	snprintf(path, sizeof(path),
		 "/sys/kernel/debug/ieee80211/phy1/hwsim/%s", name);
	fd = open(path, O_WRONLY);
	if (fd < 0 || write(fd, val, strlen(val)) < 0)
		check(0, "write %s: %s", path, strerror(errno));
	close(fd);
}

/* ---- tests ---- */

#define U(x) ((unsigned long long)(x))

static void show(const char *what, struct reader *r)
{
	printf("     %s: records %llu, gaps %llu, bad %llu | reported %llu incomplete %llu no_memory %llu receiver_full %llu delivered %llu | enobufs %d\n",
	       what, U(r->records), U(r->gaps), U(r->bad), U(r->stats.reported),
	       U(r->stats.incomplete), U(r->stats.no_memory), U(r->stats.full),
	       U(r->stats.delivered), r->enobufs);
}

static int capa_seen;

static void test_capability(void)
{
	struct msg m = new_msg(family, NL80211_CMD_GET_WIPHY);
	static char buf[65536];
	int len, done = 0, fd = nl_open(NETLINK_GENERIC);

	m.n.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
	put(&m, NL80211_ATTR_SPLIT_WIPHY_DUMP, NULL, 0);
	send(fd, &m, m.n.nlmsg_len, 0);
	while (!done && (len = recv(fd, buf, sizeof(buf), 0)) > 0) {
		struct nlmsghdr *n = (void *)buf;

		for (; NLMSG_OK(n, len); n = NLMSG_NEXT(n, len)) {
			struct nlattr *tb[NL80211_ATTR_MAX + 1];

			if (n->nlmsg_type == NLMSG_DONE) {
				done = 1;
				break;
			}
			parse(tb, NL80211_ATTR_MAX,
			      (char *)NLMSG_DATA(n) + GENL_HDRLEN,
			      n->nlmsg_len - NLMSG_LENGTH(GENL_HDRLEN));
			if (tb[NL80211_ATTR_CSI_CAPA])
				capa_seen++;
		}
	}
	close(fd);
	check(done && capa_seen == 2, "capability in the dump of both radios (%d)",
	      capa_seen);
}

static void test_refusals(void)
{
	struct reader r = reader(BIG);
	int err, st;
	pid_t pid = fork();

	if (!pid) {
		struct reader u;

		if (setgid(65534) || setuid(65534))
			_exit(99);
		u = (struct reader){ .fd = nl_open(NETLINK_GENERIC) };
		_exit(-start_on("wlan1", &u, ANY, NULL, 0, 0));
	}
	waitpid(pid, &st, 0);
	check(WIFEXITED(st) && WEXITSTATUS(st) == EPERM,
	      "a start without CAP_NET_ADMIN gives EPERM (%d)", WEXITSTATUS(st));

	err = start_on("wlan1", &r, -1, NULL, 0, 0);
	check(err == -EINVAL, "no trigger gives EINVAL (%d)", err);
	err = start_on("wlan1", &r, NL80211_CSI_TRIGGER_PEER_ACK, src_a, 1, 0);
	check(err == -EOPNOTSUPP, "a trigger the radio lacks gives EOPNOTSUPP (%d)", err);
	err = start_on("wlan1", &r, NUM_NL80211_CSI_TRIGGERS, NULL, 0, 0);
	check(err == -ERANGE || err == -EINVAL, "an unknown trigger is refused (%d)", err);
	{
		uint8_t many[5 * 6] = {};

		err = start_on("wlan1", &r, ANY, many, 5, 0);
		check(err == -EOPNOTSUPP, "too many addresses give EOPNOTSUPP (%d)", err);
	}
	err = get_stats(&r);
	check(err == -ENOENT, "counters without a session give ENOENT (%d)", err);
	updown("wlan1", 0);
	err = start_on("wlan1", &r, ANY, NULL, 0, 0);
	check(err == -ENETDOWN, "a start on a closed interface gives ENETDOWN (%d)", err);
	updown("wlan1", 1);
	channel("wlan1", 2412);
	close(r.fd);
}

static void test_stream(int fd)
{
	struct reader r = reader(BIG), second = reader(BIG);
	int err = start_retry(&r, NULL), sent;

	check(!err, "start (%d)", err);
	err = start_on("wlan1", &second, ANY, NULL, 0, 0);
	check(err == -EBUSY, "a second reader gets EBUSY (%d)", err);
	sent = tx(fd, src_a, 500, 0);
	drain(&r, 200, 0);
	get_stats(&r);
	show("stream", &r);
	check(sent == 500 && r.records == 500 && !r.gaps && !r.bad,
	      "500 frames give 500 correct records without a gap");
	check(r.ack_cookie && r.ack_cookie == r.cookie,
	      "the ACK carries the cookie of the records");
	check(stats_sum_ok(&r.stats) && r.stats.delivered == 500,
	      "the counters add up");
	close(r.fd);
	close(second.fd);
}

static void test_driver_faults(int fd)
{
	struct reader r = reader(BIG);

	hwsim_file("csi_drop_every", "10");
	start_retry(&r, NULL);
	tx(fd, src_a, 505, 0);
	drain(&r, 200, 0);
	get_stats(&r);
	show("driver drops", &r);
	check(r.stats.incomplete == 50 && r.gaps == 50 && r.records == 455 &&
	      !r.bad && stats_sum_ok(&r.stats),
	      "50 driver drops give 50 counted losses and 50 gaps");
	close(r.fd);
	hwsim_file("csi_drop_every", "0");

	r = reader(BIG);
	hwsim_file("csi_short_every", "20");
	start_retry(&r, NULL);
	tx(fd, src_a, 505, 0);
	drain(&r, 200, 0);
	get_stats(&r);
	show("short records", &r);
	check(r.stats.incomplete == 25 && r.gaps == 25 && r.records == 480 &&
	      !r.bad && stats_sum_ok(&r.stats),
	      "25 records of a wrong length are refused, counted and gaps");
	close(r.fd);
	hwsim_file("csi_short_every", "0");
}

static void test_full_socket(int fd)
{
	struct reader r = reader(256 << 10);

	start_retry(&r, NULL);
	/* two bursts that nobody reads, with a read between them */
	tx(fd, src_a, 2000, 0);
	drain(&r, 200, 0);
	tx(fd, src_a, 2000, 0);
	drain(&r, 200, 0);
	/* one more frame, so a loss at the end shows as a gap */
	tx(fd, src_a, 1, 0);
	drain(&r, 200, 0);
	get_stats(&r);
	show("full socket", &r);
	check(r.stats.full > 0 && r.gaps == r.stats.full &&
	      r.records == r.stats.delivered && r.stats.reported == 4001 &&
	      stats_sum_ok(&r.stats) && !r.bad,
	      "a full socket: every lost record is counted and is a gap");
	check(r.enobufs > 0, "the reader also gets ENOBUFS");
	close(r.fd);
}

static void test_filters(int fd)
{
	struct reader r = reader(BIG);
	struct timespec t0, t1;
	long ms;
	int err;

	err = start_on("wlan1", &r, ANY, src_b, 1, 0);
	while (err == -EBUSY) {
		usleep(10000);
		err = start_on("wlan1", &r, ANY, src_b, 1, 0);
	}
	memcpy(r.only, src_b, 6);
	tx(fd, src_a, 100, 0);
	tx(fd, src_b, 100, 0);
	drain(&r, 200, 0);
	get_stats(&r);
	show("address filter", &r);
	check(r.records == 100 && !r.foreign && r.stats.reported == 100,
	      "the address filter passes one transmitter only");
	close(r.fd);

	r = reader(BIG);
	do {
		err = start_on("wlan1", &r, ANY, NULL, 0, 100000);
		usleep(10000);
	} while (err == -EBUSY);
	clock_gettime(CLOCK_MONOTONIC, &t0);
	tx(fd, src_a, 500, 1000);
	clock_gettime(CLOCK_MONOTONIC, &t1);
	ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
	drain(&r, 200, 0);
	get_stats(&r);
	show("100 ms interval", &r);
	/* at most one per 100 ms and the first; at least half of that */
	check(r.records <= ms / 100 + 1 && r.records >= ms / 200 && !r.gaps,
	      "the least interval limits the rate, and is not a loss (500 frames in %ld ms)", ms);
	close(r.fd);
}

static void test_ends(int fd)
{
	struct reader r = reader(BIG), next;
	int err, tries;

	start_retry(&r, NULL);
	tx(fd, src_a, 100, 0);
	close(r.fd);
	next = reader(BIG);
	err = start_retry(&next, &tries);
	check(!err, "a closed socket ends the session (new start after %d tries)", tries);

	tx(fd, src_a, 100, 0);
	updown("wlan1", 0);
	drain(&next, 200, 0);
	show("interface down", &next);
	check(next.complete == 1 && next.stats.reported == 100 &&
	      stats_sum_ok(&next.stats) && next.records == 100,
	      "interface down sends CSI_COMPLETE with the final counters");
	updown("wlan1", 1);
	channel("wlan1", 2412);

	err = start_on("wlan1", &next, ANY, NULL, 0, 0);
	check(!err, "the same socket starts again (%d)", err);
	next.records = next.next_seq = 0;
	tx(fd, src_a, 50, 0);
	hwsim_file("csi_end", "1");
	drain(&next, 300, 0);
	show("driver end", &next);
	check(next.complete == 2 && next.stats.reported == 50 && next.records == 50,
	      "an end from the driver sends CSI_COMPLETE");
	err = start_on("wlan1", &next, ANY, NULL, 0, 0);
	check(!err, "a start works after an end from the driver (%d)", err);
	tx(fd, src_a, 10, 0);
	/* a change of the interface type ends it as well */
	updown("wlan1", 0);
	drain(&next, 200, 0);
	check(next.complete == 3, "third CSI_COMPLETE");
	updown("wlan1", 1);
	channel("wlan1", 2412);
	close(next.fd);
}

/* Races: traffic, starts and closes, interface changes and faults at once. */
static void test_stress(int fd, int seconds, int csi)
{
	time_t until = time(NULL) + seconds;
	pid_t txp, ifp, endp;
	unsigned long sessions = 0, records = 0, bad = 0;
	struct reader r;
	int st;

	if (csi)
		hwsim_file("csi_drop_every", "7");
	txp = fork();
	if (!txp) {
		while (time(NULL) < until)
			tx(fd, src_a, 50, 0);
		_exit(0);
	}
	ifp = fork();
	if (!ifp) {
		while (time(NULL) < until) {
			usleep(30000);
			updown("wlan1", 0);
			updown("wlan1", 1);
			channel("wlan1", 2412);
		}
		_exit(0);
	}
	endp = fork();
	if (!endp) {
		while (time(NULL) < until) {
			usleep(7000);
			if (csi)
				hwsim_file("csi_end", "1");
		}
		_exit(0);
	}
	while (csi && time(NULL) < until) {
		r = reader(64 << 10);
		if (!start_on("wlan1", &r, ANY, NULL, 0, 0))
			sessions++;
		drain(&r, 1, get_stats(&r));
		records += r.records;
		bad += r.bad;
		close(r.fd);
	}
	waitpid(txp, &st, 0);
	waitpid(ifp, &st, 0);
	waitpid(endp, &st, 0);
	if (!csi)
		return;
	hwsim_file("csi_drop_every", "0");
	check(sessions > 20 && !bad,
	      "stress for %d s: %lu sessions, %lu records, %lu bad", seconds,
	      sessions, records, bad);

	updown("wlan1", 1);
	channel("wlan1", 2412);
	r = reader(BIG);
	st = start_retry(&r, NULL);
	tx(fd, src_a, 100, 0);
	drain(&r, 200, 0);
	check(!st && r.records == 100 && !r.gaps,
	      "a normal session works after the stress (%d, %llu records)", st,
	      U(r.records));
	close(r.fd);
}

static int find_family(void)
{
	struct msg m = new_msg(GENL_ID_CTRL, CTRL_CMD_GETFAMILY);
	struct nlattr *tb[CTRL_ATTR_MAX + 1];
	struct nlmsghdr *n;
	static char buf[65536];
	int len, fd = nl_open(NETLINK_GENERIC);

	put(&m, CTRL_ATTR_FAMILY_NAME, "nl80211", 8);
	send(fd, &m, m.n.nlmsg_len, 0);
	len = recv(fd, buf, sizeof(buf), 0);
	close(fd);
	n = (void *)buf;
	if (len < 0 || n->nlmsg_type != GENL_ID_CTRL)
		return -1;
	parse(tb, CTRL_ATTR_MAX, (char *)NLMSG_DATA(n) + GENL_HDRLEN,
	      n->nlmsg_len - NLMSG_LENGTH(GENL_HDRLEN));
	return *(uint16_t *)DATA(tb[CTRL_ATTR_FAMILY_ID]);
}

int main(void)
{
	int fd, i;

	setvbuf(stdout, NULL, _IONBF, 0);
	if (getpid() == 1) {
		mkdir("/proc", 0755);
		mkdir("/sys", 0755);
		mount("proc", "/proc", "proc", 0, NULL);
		mount("sysfs", "/sys", "sysfs", 0, NULL);
		mount("debugfs", "/sys/kernel/debug", "debugfs", 0, NULL);
	}
	for (i = 0; i < 100 && !if_nametoindex("wlan1"); i++)
		usleep(100000);
	family = find_family();
	printf("nl80211 family %d, wlan0 %d, wlan1 %d\n", family,
	       if_nametoindex("wlan0"), if_nametoindex("wlan1"));

	for (i = 0; i < 2; i++) {
		const char *name = i ? "wlan1" : "wlan0";
		int a = iface(name, NL80211_IFTYPE_MONITOR);
		int b = updown(name, 1), c = channel(name, 2412);

		check(!a && !b && !c, "%s is a monitor on 2412 MHz (%d %d %d)",
		      name, a, b, c);
	}
	fd = tx_open();
	/*
	 * "csi_test=control" on the kernel command line: the same traffic and
	 * interface changes without CSI, to tell an old fault from a new one.
	 * Works on a kernel without the patch.
	 */
	if (getenv("csi_test") && !strcmp(getenv("csi_test"), "control")) {
		test_stress(fd, 15, 0);
		goto out;
	}
	test_capability();
	test_refusals();
	test_stream(fd);
	test_driver_faults(fd);
	test_full_socket(fd);
	test_filters(fd);
	test_ends(fd);
	test_stress(fd, 15, 1);
out:

	printf("RESULT %d passed, %d failed\n", passed, failed);
	if (getpid() == 1) {
		sync();
		reboot(RB_POWER_OFF);
	}
	return failed != 0;
}
