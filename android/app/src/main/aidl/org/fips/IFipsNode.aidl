// A FIPS node another app on the device runs, shared with this one.
//
// Bind with Intent("org.fips.NODE") and hold the permission
// org.fips.permission.USE_NODE. The data plane is a packet pipe: run
// fips-host's netstack on it (fips_host::share::Client). Requests and
// answers are fips_host::share::Request / Response in their JSON forms.
package org.fips;

interface IFipsNode {
    /** The protocol this service speaks; 1 for now. */
    int protocolVersion();

    /**
     * Attach the calling app. Returns its end of the packet pipe (a packet
     * socket: one IPv6 packet per message, both ways), or null on failure.
     * `info` gets "grant", JSON:
     * {"npub": "...", "addr": "fd..", "block": [first, last], "listen": []},
     * or "error". The identity (npub, addr) is the one the app's sockets act
     * for; the block is the ports it dials from. Attaching again lets the
     * previous attachment go.
     */
    ParcelFileDescriptor attach(out Bundle info);

    /** A Request as JSON; the Response as JSON. */
    String request(String requestJson);

    /** The mesh address of an npub, registered with the node: a Response. */
    String resolve(String npub);

    /** Ask to listen on a port (TCP and UDP): a Response. */
    String listen(int port);

    /** The node's status (peers, and whether reading them works): a Response. */
    String status();

    /** Let go: the pipe closes and the app's ports are freed. */
    void detach();
}
