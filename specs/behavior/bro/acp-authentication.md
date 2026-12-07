# ACP authentication boundaries

ACP agent authentication and provider routing authentication are independent.
An independently configured direct adapter authenticates its own upstream
account; the gateway obtains provider credentials through its configured
provider login/import path. A
failure on one axis must not be presented as a failure of the other.

For a gateway-bound launch, BRO supplies the selected gateway endpoint and
client bearer through the catalog-specific environment/configuration binding.
When the adapter advertises provider management, BRO also sets and confirms the
binding with `providers/set` and `providers/list`; a mismatch aborts before a
prompt or usable manager session. It uses a temporary home and forwards only
runtime environment plumbing; provider credentials and existing agent login
profiles are not inherited.

The one-shot prompt does not perform an interactive adapter login. The manager
owns authentication interactions on an external stdio connection and handles
forwarded permission requests. Direct adapters use their explicitly supplied
configuration and environment. BRO does not turn an adapter login into a
provider credential or retry a paid prompt after failure.

Provider-login commands are different: a configured provider may explicitly use
its vendor CLI to acquire or import a credential. It does not need to launch an
ACP adapter to do so. Credentials, method arguments and provider errors must not
be exposed as user-visible capability metadata or mixed into model input.

BRO launches a selected adapter using the gateway endpoint and an explicitly
supplied client credential. Direct stdio adapters use the configuration provided
by their local operator. The service handles provider login independently.
See the [BRO ACP client](../../../apps/bro/src/acp.rs), [stdio supervisor](../../../apps/bro/src/acp/serve.rs),
[provider commands](../../../apps/bitrouter/src/commands.rs), and
[ACP initialization protocol](https://agentclientprotocol.com/protocol/initialization).
