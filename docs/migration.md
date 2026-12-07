# API migration

For code that used `udepe` as a library before it was split into
`udepe-transport` and `udepe-relay`. The `udepe` package now holds only the
command line.

The old API exposed `mio` types, so its caller had to own a `mio` poller. The
new one owns the poller: a `Reactor` hands out opaque `SocketId`s, and no
type of `mio`, `socket2` or `quinn-udp` appears in a public signature.

| Before | After |
| --- | --- |
| `udp::resolve`, `udp::canonical`, `udp::MAX_DATAGRAM` | Same names in `udepe_transport` |
| `udp::send` | `udepe_transport::send_to` |
| `udp::bind` | `Reactor::bind` |
| `udp::socket_for` followed by `Socket::connect` | `Reactor::connect` |
| `batch::Socket::new` and `Socket::source`, registered with a `mio::Registry` | `Reactor::bind` or `Reactor::connect`, which register the socket |
| `mio::Poll::poll` and a `mio::Token` per socket | `Reactor::poll`, then `Reactor::next_ready` yielding `SocketId`s |
| `batch::Socket::recv`, `Socket::send` | `Reactor::recv`, `Reactor::send` |
| `batch::RecvBatch`, `batch::Received` | Same names in `udepe_transport` |
| `listen::Listener::bind(..).forward_to(..)` | `udepe_relay::Relay::bind` |
| `Listener::turn`, `Listener::run` with an output | `Relay::turn`, `Relay::run` with an observer that is shown each buffer |
| `Listener` without `forward_to` | A loop over `Reactor::poll` and `Reactor::recv` |
| `proxy::Proxy::new`, `forward`, `relay_replies`, `expire`, `timeout` | `Relay` does all of it; `udepe_relay::Sessions` is the table alone, for a caller that drives its own sockets |
| `proxy::Proxy::session_count` | `Relay::session_count` |
| `proxy::DEFAULT_IDLE_TIMEOUT` | `udepe_relay::DEFAULT_IDLE_TIMEOUT` |
| `io::Error` from every call | `udepe_transport::Error` and `udepe_relay::Error`, each with a `kind()` and a conversion into `io::Error` |

Two behaviours changed with the move:

* A failed send reports how many datagrams of the call went out before it
  failed (`SendError::sent`).
* A relay no longer announces its address before its upstream has been
  resolved, because `Relay::bind` takes the upstream address.
