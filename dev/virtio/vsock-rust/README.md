## Configuring vsock-bridge ports

Vsock-bridge facilitates communication between the Host, the TEE device, and a Guest VM.

**In a Guest VM:**
*   **Inbound ports:** Incoming vsock connections *from the Host*, declared in the `PORT_MAP` array.
*   **Outbound ports:** Outgoing vsock connections *to the TEE device or Host*, declared in the `TIPC_TO_VSOCK_MAPPINGS` array.

**In a TEE image:**
*   **Inbound ports:** Incoming vsock connections *from the Host or Guest VM*, declared in the `PORT_MAP` array.
*   There is currently no use case for outgoing vsock connections from a TEE, so outbound ports are not typically configured.

The Rust source files defining the `PORT_MAP` and `TIPC_TO_VSOCK_MAPPINGS` arrays are decided by the `VSOCK_BRIDGE_INBOUND_PORTS_SRC` and `VSOCK_BRIDGE_OUTBOUND_PORTS_SRC` make variables respectively. To remap these arrays, assign the variables to the location of a new Rust source file, relative to the Android root. This completely overwrites the previous array declarations.

If the respective make variables are left empty, vsock-bridge will default to `src/default_inbound_ports.rs` and `src/default_outbound_ports.rs`, which can be used as a starting template.
