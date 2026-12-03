# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# ===========================================================================
# system/obs/token/CMakeLists.txt — token 计量入口（P-11）独立构建单元
#
# 只依赖内核导出的 [SC] 契约头，源码树的 kernel/include/uapi 不能直接当
# include 根：那里是原样内核头，linux/types.h 会拒绝用户态使用，stddef.h
# 会去找只在内核内部存在的 linux/compiler_types.h。两种入口各自取头：
#
#   1. CI 门禁：先 headers_install，再把导出根经 -DAIRY_HDR_ROOT 传进来。
#        make -C kernel O=<obj> headers_install INSTALL_HDR_PATH=<hdr>
#        cmake -S system/obs/token -B <tmp> -DAIRY_HDR_ROOT=<hdr>/include
#   2. RPM 构建：不传变量，默认取 kernel/include/uapi（%prep 已把它还原到
#      构建顶目录的 kernel/ 下），并用 -idirafter 排在系统目录之后，使
#      linux/types.h 仍取自系统 UAPI。
#        cmake -S obs/token -B <tmp>
#
# 产物：airy-token，安装到 bin/。运行期依赖 /proc/airy 与 /dev/airy_token。
# ===========================================================================

cmake_minimum_required(VERSION 3.20)

project(airy_obs_token VERSION 0.0.5 LANGUAGES C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

if(DEFINED AIRY_HDR_ROOT)
	if(NOT EXISTS "${AIRY_HDR_ROOT}/linux/airymax/token.h")
		message(FATAL_ERROR "导出树缺少 linux/airymax/token.h")
	endif()
else()
	set(AIRY_UAPI_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../../kernel/include/uapi"
		CACHE PATH "[SC] 共享契约头目录")
	if(NOT EXISTS "${AIRY_UAPI_DIR}/linux/airymax/token.h")
		message(FATAL_ERROR "找不到 [SC] 契约头: ${AIRY_UAPI_DIR}")
	endif()
endif()

add_executable(airy-token airy_token.c ../common/obs_view.c)
target_compile_options(airy-token PRIVATE
	-Wall -Wextra -Werror -D_GNU_SOURCE)
if(DEFINED AIRY_HDR_ROOT)
	target_include_directories(airy-token PRIVATE
		${AIRY_HDR_ROOT}
		${CMAKE_CURRENT_SOURCE_DIR}/../common)
else()
	target_compile_options(airy-token PRIVATE
		-idirafter "${AIRY_UAPI_DIR}")
	target_include_directories(airy-token PRIVATE
		${CMAKE_CURRENT_SOURCE_DIR}/../common)
endif()

install(TARGETS airy-token RUNTIME DESTINATION bin)
