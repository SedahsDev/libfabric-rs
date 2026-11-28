// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0

// Bindgen entry point. fabric.h declares the bootstrap API
// (fi_getinfo/fi_fabric/fi_freeinfo/fi_dupinfo/fi_version/fi_strerror);
// the sub-headers add the types, attributes and constants of domains,
// endpoints, AVs, CQs, tagged messaging, RMA, atomics, EQs, connection
// management and collectives; shim.h adds the extern wrappers for the
// static-inline dispatchers this crate exposes (see shim.h for why they
// exist and how the set grows per PR). Provider-specific extensions
// (rdma/fi_ext_*.h) are deliberately NOT included: they are a later,
// per-provider surface (charter: v1 non-goal beyond sockets/tcp).
#include "shim.h"
