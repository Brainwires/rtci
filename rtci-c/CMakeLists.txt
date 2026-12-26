cmake_minimum_required(VERSION 3.16)
project(rtci_c VERSION 0.8.3 LANGUAGES C CXX)

include(GNUInstallDirs)
include(CMakePackageConfigHelpers)

option(RTCI_BUILD_SHARED "Import and install the shared library (cdylib)" ON)
option(RTCI_BUILD_STATIC "Import and install the static library (staticlib)" ON)
option(RTCI_DEFAULT_STATIC "Alias rtci::rtci to rtci::rtci_static instead of rtci::rtci_shared" OFF)
option(RTCI_BUILD_EXAMPLES "Build the C11 and C++17 examples" ON)

if(NOT RTCI_BUILD_SHARED AND NOT RTCI_BUILD_STATIC)
  message(FATAL_ERROR "At least one of RTCI_BUILD_SHARED or RTCI_BUILD_STATIC must be ON.")
endif()

if(NOT DEFINED RTCI_LIB_DIR OR "${RTCI_LIB_DIR}" STREQUAL "")
  if(CMAKE_BUILD_TYPE STREQUAL "Release" AND EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/../target/release")
    set(RTCI_LIB_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../target/release")
  else()
    set(RTCI_LIB_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../target/debug")
  endif()
endif()
get_filename_component(RTCI_LIB_DIR "${RTCI_LIB_DIR}" ABSOLUTE)

set(RTCI_INCLUDE_DIR "${CMAKE_CURRENT_SOURCE_DIR}/include")

# Platform-specific library file names produced by cargo for crate-type = ["cdylib", "staticlib"].
if(WIN32)
  set(RTCI_SHARED_LIB_NAME "rtci_c.dll")
  set(RTCI_SHARED_IMPLIB_NAME "rtci_c.dll.lib")
  set(RTCI_STATIC_LIB_NAME "rtci_c.lib")
  set(RTCI_STATIC_SYSTEM_LIBS ws2_32 bcrypt userenv ntdll advapi32 crypt32)
  set(RTCI_PC_PRIVATE_LIBS "-lws2_32 -lbcrypt -luserenv -lntdll -ladvapi32 -lcrypt32")
elseif(APPLE)
  set(RTCI_SHARED_LIB_NAME "librtci_c.dylib")
  set(RTCI_STATIC_LIB_NAME "librtci_c.a")
  set(RTCI_STATIC_SYSTEM_LIBS "-framework Security" "-framework CoreFoundation" pthread m)
  set(RTCI_PC_PRIVATE_LIBS "-framework Security -framework CoreFoundation -lpthread -lm")
else()
  set(RTCI_SHARED_LIB_NAME "librtci_c.so")
  set(RTCI_STATIC_LIB_NAME "librtci_c.a")
  set(RTCI_STATIC_SYSTEM_LIBS pthread dl m)
  set(RTCI_PC_PRIVATE_LIBS "-lpthread -ldl -lm")
endif()

set(RTCI_SHARED_LIB_PATH "${RTCI_LIB_DIR}/${RTCI_SHARED_LIB_NAME}")
set(RTCI_STATIC_LIB_PATH "${RTCI_LIB_DIR}/${RTCI_STATIC_LIB_NAME}")

if(RTCI_BUILD_SHARED)
  if(NOT EXISTS "${RTCI_SHARED_LIB_PATH}")
    message(FATAL_ERROR
      "Could not find ${RTCI_SHARED_LIB_PATH}. Build it first with:\n"
      "  cargo build -p rtci-c [--release]")
  endif()
  add_library(rtci_shared SHARED IMPORTED GLOBAL)
  set_target_properties(rtci_shared PROPERTIES
    IMPORTED_LOCATION "${RTCI_SHARED_LIB_PATH}"
    INTERFACE_INCLUDE_DIRECTORIES "${RTCI_INCLUDE_DIR}"
  )
  if(WIN32 AND EXISTS "${RTCI_LIB_DIR}/${RTCI_SHARED_IMPLIB_NAME}")
    set_target_properties(rtci_shared PROPERTIES
      IMPORTED_IMPLIB "${RTCI_LIB_DIR}/${RTCI_SHARED_IMPLIB_NAME}"
    )
  endif()
  add_library(rtci::rtci_shared ALIAS rtci_shared)
endif()

if(RTCI_BUILD_STATIC)
  if(NOT EXISTS "${RTCI_STATIC_LIB_PATH}")
    message(FATAL_ERROR
      "Could not find ${RTCI_STATIC_LIB_PATH}. Build it first with:\n"
      "  cargo build -p rtci-c [--release]")
  endif()
  add_library(rtci_static STATIC IMPORTED GLOBAL)
  set_target_properties(rtci_static PROPERTIES
    IMPORTED_LOCATION "${RTCI_STATIC_LIB_PATH}"
    INTERFACE_INCLUDE_DIRECTORIES "${RTCI_INCLUDE_DIR}"
    INTERFACE_LINK_LIBRARIES "${RTCI_STATIC_SYSTEM_LIBS}"
  )
  add_library(rtci::rtci_static ALIAS rtci_static)
endif()

if(RTCI_DEFAULT_STATIC OR NOT RTCI_BUILD_SHARED)
  add_library(rtci::rtci ALIAS rtci_static)
  set(RTCI_ACTIVE_TARGET rtci::rtci_static)
else()
  add_library(rtci::rtci ALIAS rtci_shared)
  set(RTCI_ACTIVE_TARGET rtci::rtci_shared)
endif()

if(RTCI_BUILD_EXAMPLES AND UNIX)
  enable_testing()

  add_executable(c_datachannel_loopback examples/c_datachannel_loopback.c)
  set_target_properties(c_datachannel_loopback PROPERTIES
    C_STANDARD 11
    C_STANDARD_REQUIRED ON
    C_EXTENSIONS OFF
    BUILD_RPATH "${RTCI_LIB_DIR}"
  )
  target_compile_options(c_datachannel_loopback PRIVATE -Wall -Wextra -Werror)
  target_link_libraries(c_datachannel_loopback PRIVATE rtci::rtci)
  add_test(NAME c_datachannel_loopback COMMAND c_datachannel_loopback)

  add_executable(c_media_loopback examples/c_media_loopback.c)
  set_target_properties(c_media_loopback PROPERTIES
    C_STANDARD 11
    C_STANDARD_REQUIRED ON
    C_EXTENSIONS OFF
    BUILD_RPATH "${RTCI_LIB_DIR}"
  )
  target_compile_options(c_media_loopback PRIVATE -Wall -Wextra -Werror)
  target_link_libraries(c_media_loopback PRIVATE rtci::rtci)
  add_test(NAME c_media_loopback COMMAND c_media_loopback)

  add_executable(cpp_datachannel_loopback examples/cpp_datachannel_loopback.cpp)
  set_target_properties(cpp_datachannel_loopback PROPERTIES
    CXX_STANDARD 17
    CXX_STANDARD_REQUIRED ON
    CXX_EXTENSIONS OFF
    BUILD_RPATH "${RTCI_LIB_DIR}"
  )
  target_compile_options(cpp_datachannel_loopback PRIVATE -Wall -Wextra -Werror)
  target_link_libraries(cpp_datachannel_loopback PRIVATE rtci::rtci)
  add_test(NAME cpp_datachannel_loopback COMMAND cpp_datachannel_loopback)

  add_executable(c_browser_peer examples/c_browser_peer.c)
  set_target_properties(c_browser_peer PROPERTIES
    C_STANDARD 11
    C_STANDARD_REQUIRED ON
    C_EXTENSIONS OFF
    BUILD_RPATH "${RTCI_LIB_DIR}"
  )
  target_compile_options(c_browser_peer PRIVATE -Wall -Wextra -Werror)
  target_link_libraries(c_browser_peer PRIVATE rtci::rtci)
endif()

# Install headers, libraries, CMake package config, and pkg-config file.
install(FILES "${RTCI_INCLUDE_DIR}/rtci.h" DESTINATION "${CMAKE_INSTALL_INCLUDEDIR}")

if(RTCI_BUILD_SHARED)
  install(FILES "${RTCI_SHARED_LIB_PATH}" DESTINATION "${CMAKE_INSTALL_LIBDIR}")
  if(WIN32 AND EXISTS "${RTCI_LIB_DIR}/${RTCI_SHARED_IMPLIB_NAME}")
    install(FILES "${RTCI_LIB_DIR}/${RTCI_SHARED_IMPLIB_NAME}" DESTINATION "${CMAKE_INSTALL_LIBDIR}")
  endif()
endif()

if(RTCI_BUILD_STATIC)
  install(FILES "${RTCI_STATIC_LIB_PATH}" DESTINATION "${CMAKE_INSTALL_LIBDIR}")
endif()

configure_package_config_file(
  "${CMAKE_CURRENT_SOURCE_DIR}/cmake/rtciConfig.cmake.in"
  "${CMAKE_CURRENT_BINARY_DIR}/rtciConfig.cmake"
  INSTALL_DESTINATION "${CMAKE_INSTALL_LIBDIR}/cmake/rtci"
  PATH_VARS CMAKE_INSTALL_INCLUDEDIR CMAKE_INSTALL_LIBDIR
)

write_basic_package_version_file(
  "${CMAKE_CURRENT_BINARY_DIR}/rtciConfigVersion.cmake"
  VERSION "${PROJECT_VERSION}"
  COMPATIBILITY SameMajorVersion
)

install(
  FILES
    "${CMAKE_CURRENT_BINARY_DIR}/rtciConfig.cmake"
    "${CMAKE_CURRENT_BINARY_DIR}/rtciConfigVersion.cmake"
  DESTINATION "${CMAKE_INSTALL_LIBDIR}/cmake/rtci"
)

configure_file(
  "${CMAKE_CURRENT_SOURCE_DIR}/rtci.pc.in"
  "${CMAKE_CURRENT_BINARY_DIR}/rtci.pc"
  @ONLY
)
install(FILES "${CMAKE_CURRENT_BINARY_DIR}/rtci.pc" DESTINATION "${CMAKE_INSTALL_LIBDIR}/pkgconfig")
