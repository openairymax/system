// SPDX-License-Identifier: GPL-2.0-only
/*
 * Copyright (c) 2025-2026 SPHARX Ltd. All Rights Reserved.
 *
 * airymaxmon.c — AirymaxOS 实时监控守护进程
 *
 * 职责：
 *   每秒汇总内核已发布的只读观测面并输出一行结构化状态：故障环
 *   （/proc/airy/fault_log 的 pending 与 lost）、IPC 计数
 *   （/sys/airy/ipc/stats 的 error、backpressure、fast_ratio_pct）、
 *   调度分派总数（/sys/airy/sched/stats 的 total）。Agent 数按
 *   /proc/airy/agents 下的条目计，该目录由 token 计量在首个真实
 *   事件发生时创建。
 *
 * 信号处理：
 *   SIGINT / SIGTERM — 优雅退出（设置 stop_flag，主循环检测后退出）
 *
 * [IND] 完全独立层（agent-linux 专属实现）。
 *
 * 相关文档：
 *   docs/AirymaxOS/10-architecture/07-directory-structure.md §4.7
 *   kernel/include/uapi/linux/airymax/error.h
 */

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

/* [SC] 共享契约头文件（通过 -idirafter ../kernel/include/uapi 引用） */
#include <linux/airymax/error.h>

/* ─── 常量 ──────────────────────────────────────────────────────────── */

#define AIRYMAXMON_NAME		"airymaxmon"
#define AIRYMAXMON_VERSION	"0.1.1"
#define AIRYMAXMON_INTERVAL_S	1
#define AIRYMAXMON_FAULT_PATH	"/proc/airy/fault_log"
#define AIRYMAXMON_IPC_PATH	"/sys/airy/ipc/stats"
#define AIRYMAXMON_SCHED_PATH	"/sys/airy/sched/stats"
#define AIRYMAXMON_AGENT_DIR	"/proc/airy/agents"
#define AIRYMAXMON_BUF		4096

/* ─── 全局状态 ──────────────────────────────────────────────────────── */

static volatile sig_atomic_t g_stop_flag = 0;

/* ─── 信号处理 ──────────────────────────────────────────────────────── */

static void airymaxmon_signal_handler(int signum)
{
	(void)signum;
	g_stop_flag = 1;
}

static int airymaxmon_install_signal_handlers(void)
{
	struct sigaction sa;

	memset(&sa, 0, sizeof(sa));
	sa.sa_handler = airymaxmon_signal_handler;
	sigemptyset(&sa.sa_mask);
	sa.sa_flags = 0;

	if (sigaction(SIGINT, &sa, NULL) < 0) {
		perror(AIRYMAXMON_NAME ": sigaction(SIGINT)");
		return -1;
	}
	if (sigaction(SIGTERM, &sa, NULL) < 0) {
		perror(AIRYMAXMON_NAME ": sigaction(SIGTERM)");
		return -1;
	}

	/* 忽略 SIGPIPE（写入已关闭的管道时不中断） */
	sa.sa_handler = SIG_IGN;
	if (sigaction(SIGPIPE, &sa, NULL) < 0) {
		perror(AIRYMAXMON_NAME ": sigaction(SIGPIPE)");
		return -1;
	}

	return 0;
}

/* ─── 观测面读取 ────────────────────────────────────────────────────── */

/*
 * airymaxmon_read - 读取一个只读观测面
 *
 * 返回值：≥ 0 为字节数；-1 为失败（文件不存在或读取错误）。
 */
static ssize_t airymaxmon_read(const char *path, char *buf, size_t bufsz)
{
	int fd;
	ssize_t n;

	fd = open(path, O_RDONLY | O_CLOEXEC);
	if (fd < 0)
		return -1;

	n = read(fd, buf, bufsz - 1);
	close(fd);

	if (n < 0)
		return -1;

	buf[n] = '\0';
	return n;
}

/*
 * airymaxmon_parse_field - 从观测面文本中解析 "key: value" 字段
 *
 * 返回值：≥ 0 为字段值（long）；-1 为字段不存在。
 */
static long airymaxmon_parse_field(const char *text, const char *key)
{
	const char *p;
	size_t keylen = strlen(key);

	p = text;
	while (p && *p) {
		if (strncmp(p, key, keylen) == 0 && p[keylen] == ':') {
			const char *v = p + keylen + 1;

			while (*v == ' ' || *v == '\t')
				v++;
			return strtol(v, NULL, 10);
		}
		p = strchr(p, '\n');
		if (p)
			p++;
	}
	return -1;
}

/*
 * airymaxmon_count_agents - 数 /proc/airy/agents 下的条目
 *
 * 目录不存在（无任何 Agent 计量数据）时返回 0。
 */
static long airymaxmon_count_agents(void)
{
	struct dirent *de;
	DIR *dir;
	long n = 0;

	dir = opendir(AIRYMAXMON_AGENT_DIR);
	if (!dir)
		return 0;

	while ((de = readdir(dir)) != NULL) {
		if (de->d_name[0] != '.')
			n++;
	}
	closedir(dir);
	return n;
}

/*
 * airymaxmon_classify - 按故障环状态评估健康度
 *
 * lost 非零说明 A-UEF 环已丢事件，比待取事件更严重。
 */
static const char *airymaxmon_classify(long pending, long lost)
{
	if (pending < 0)
		return "UNKNOWN";
	if (lost > 0)
		return "CRITICAL";
	if (pending > 0)
		return "DEGRADED";
	return "HEALTHY";
}

/* ─── 主循环 ────────────────────────────────────────────────────────── */

static int airymaxmon_main_loop(void)
{
	unsigned long iter = 0;
	char buf[AIRYMAXMON_BUF];

	fprintf(stdout,
		AIRYMAXMON_NAME " v" AIRYMAXMON_VERSION
		" 启动 — 间隔=%ds 故障环=%s IPC=%s 调度=%s\n",
		AIRYMAXMON_INTERVAL_S, AIRYMAXMON_FAULT_PATH,
		AIRYMAXMON_IPC_PATH, AIRYMAXMON_SCHED_PATH);
	fflush(stdout);

	while (!g_stop_flag) {
		struct timespec ts;
		long pending = -1;
		long lost = -1;
		long ipc_err = -1;
		long ipc_bp = -1;
		long fast_pct = -1;
		long sched_total = -1;
		const char *health;

		clock_gettime(CLOCK_REALTIME, &ts);
		iter++;

		if (airymaxmon_read(AIRYMAXMON_FAULT_PATH, buf,
				    sizeof(buf)) < 0) {
			fprintf(stderr, "[%lld.%09ld] " AIRYMAXMON_NAME
				": 读取 %s 失败: %s\n",
				(long long)ts.tv_sec, ts.tv_nsec,
				AIRYMAXMON_FAULT_PATH, strerror(errno));
		} else {
			pending = airymaxmon_parse_field(buf, "pending");
			lost = airymaxmon_parse_field(buf, "lost");
		}

		if (airymaxmon_read(AIRYMAXMON_IPC_PATH, buf,
				    sizeof(buf)) >= 0) {
			ipc_err = airymaxmon_parse_field(buf, "error");
			ipc_bp = airymaxmon_parse_field(buf, "backpressure");
			fast_pct = airymaxmon_parse_field(buf,
							  "fast_ratio_pct");
		}

		if (airymaxmon_read(AIRYMAXMON_SCHED_PATH, buf,
				    sizeof(buf)) >= 0)
			sched_total = airymaxmon_parse_field(buf, "total");

		health = airymaxmon_classify(pending, lost);

		fprintf(stdout,
			"[%lld.%09ld] iter=%lu health=%s agents=%ld "
			"fault_pending=%ld fault_lost=%ld ipc_error=%ld "
			"ipc_backpressure=%ld ipc_fast_pct=%ld "
			"sched_total=%ld\n",
			(long long)ts.tv_sec, ts.tv_nsec, iter, health,
			airymaxmon_count_agents(), pending, lost, ipc_err,
			ipc_bp, fast_pct, sched_total);

		if (pending > 0) {
			fprintf(stdout,
				"  ↳ 故障参考: CAP_FORGED=0x%x "
				"CAP_LEAK=0x%x RING_CORRUPT=0x%x "
				"TIMEOUT=0x%x\n",
				AIRY_FAULT_CAP_FORGED,
				AIRY_FAULT_CAP_LEAK,
				AIRY_FAULT_RING_CORRUPT,
				AIRY_FAULT_TIMEOUT);
		}

		fflush(stdout);

		/* sleep 1 秒（可被信号打断） */
		sleep(AIRYMAXMON_INTERVAL_S);
	}

	fprintf(stdout, "\n" AIRYMAXMON_NAME ": 收到退出信号，终止监控 "
		"(iter=%lu)\n", iter);
	return 0;
}

/* ─── 使用说明 ──────────────────────────────────────────────────────── */

static void airymaxmon_usage(FILE *out, const char *prog)
{
	fprintf(out,
		"用法: %s [-h] [-v]\n\n"
		"每秒汇总故障环、IPC 与调度观测面并打印一行状态。\n\n"
		"选项:\n"
		"  -h, --help     显示本帮助\n"
		"  -v, --version  显示版本\n",
		prog);
}

int main(int argc, char **argv)
{
	int opt;
	const char *prog = argv[0] ? argv[0] : AIRYMAXMON_NAME;

	while ((opt = getopt(argc, argv, "hv")) != -1) {
		switch (opt) {
		case 'h':
			airymaxmon_usage(stdout, prog);
			return EXIT_SUCCESS;
		case 'v':
			fprintf(stdout, AIRYMAXMON_NAME " v"
				AIRYMAXMON_VERSION "\n");
			return EXIT_SUCCESS;
		default:
			airymaxmon_usage(stderr, prog);
			return EXIT_FAILURE;
		}
	}

	if (airymaxmon_install_signal_handlers() < 0)
		return EXIT_FAILURE;

	return airymaxmon_main_loop() == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}
