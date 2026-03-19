const PORT_MAP: &[TipcPort] = &[
    // Reserved privileged ports
    // connections on port zero must send port name in first packet
    TipcPort::new(0, c""),
    // Privileged ports
    #[cfg(feature = "authmgr")]
    TipcPort::new(1, c"ahss.authmgr.IAuthMgrAuthorization/default.bnd"),
    #[cfg(feature = "widevine_aidl_comm")]
    TipcPort::new(6, c"com.android.trusty.widevine.transact"),
    #[cfg(feature = "gatekeeper")]
    TipcPort::new(8, c"com.android.trusty.gatekeeper"),
    #[cfg(feature = "keymint")]
    TipcPort::new(9, c"com.android.trusty.keymint"),
    #[cfg(feature = "vintf_ta")]
    TipcPort::new(10, c"com.android.trusty.vintf"),
    #[cfg(feature = "keymint_commservice")]
    TipcPort::new(11, c"com.android.trusty.keymint.commservice"),
    // TODO(b/451194187): Only expose this on desktop.
    #[cfg(feature = "keymint_provisioning")]
    TipcPort::new(12, c"com.android.trusty.rust.KeyMintProvisioningService.V1"),
    #[cfg(feature = "gatekeeper_with_thal")]
    TipcPort::new(13, c"android.hardware.gatekeeper.IGatekeeper/default"),
    #[cfg(feature = "placeholder_shared_secret")]
    TipcPort::new(14, c"android.hardware.security.hwcrypto.sharedsecret/default.bnd"),
    #[cfg(feature = "fingerguard")]
    TipcPort::new(15, c"com.android.desktop.trusty.fingerguard"),
    #[cfg(feature = "keymint_provisioning_with_thal")]
    TipcPort::new(16, c"android.trusty.provisioning.IProvisioning/security_vm_keymint"),
    #[cfg(feature = "cmd_processor_service")]
    TipcPort::new(17, c"android.trusty.cmdprocessor.ICommandProcessor/default"),
    #[cfg(feature = "mem_share_service")]
    TipcPort::new(18, c"android.trusty.membuf.IMemoryBufferShareVm/default"),
    #[cfg(feature = "vm_attestation_service")]
    TipcPort::new(19, c"android.trusty.vm_attestation.IVmAttestation/default"),
    #[cfg(feature = "secureclock_service")]
    TipcPort::new(20, c"android.hardware.security.secureclock.ISecureClock/default"),
    #[cfg(feature = "remotelyprovisionedcomponent_default")]
    TipcPort::new(21, c"IRemotelyProvisionedComponent/default"),
    #[cfg(feature = "keymint_device")]
    TipcPort::new(22, c"android.hardware.security.keymint.IKeyMintDevice/default"),
    #[cfg(feature = "hat_seed_provisioning")]
    TipcPort::new(23, c"com.android.trusty.face.HatSeedProvisioning.V1"),
];
