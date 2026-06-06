const TIPC_TO_VSOCK_MAPPINGS: &[TipcToVsockMapping] = &[
    #[cfg(feature = "tipc_vsock_forwarder")]
    TipcToVsockMapping::new(
        c"com.android.trusty.vsock.forwarder",
        TransportKind::DriverFFAMsg(TRUSTY_SP_ID),
        VsockAddr { cid: 2, port: 0 },
        &[],
    ),
    #[cfg(feature = "tipc_vsock_authmgr")]
    TipcToVsockMapping::new(
        c"ahss.authmgr.IAuthMgrAuthorization/default.bnd",
        TransportKind::DriverFFAMsg(TRUSTY_SP_ID),
        VsockAddr { cid: 2, port: 1 },
        &[
            Uuid::new(
                // trusty/user/app/authmgr/authmgr-fe/app/manifest.json
                0x9b3c1e9e,
                0x1808,
                0x4b98,
                [0x8f, 0xa9, 0x85, 0x92, 0xdf, 0xf3, 0xa3, 0x37],
            ),
            Uuid::new(
                // trusty/user/app/authmgr/authmgr-be/lib/manifest.json
                0x1c966e25,
                0x7729,
                0x4122,
                [0x8f, 0xb6, 0xcc, 0xd2, 0xb6, 0x12, 0x43, 0x0c],
            ),
            Uuid::new(
                // trusty/user/app/sample/vintf/app/manifest.json
                0xd2d10228,
                0x107c,
                0x4f7b,
                [0x9c, 0x52, 0x86, 0xdc, 0xe8, 0x00, 0x70, 0x49],
            ),
        ],
    ),
];
