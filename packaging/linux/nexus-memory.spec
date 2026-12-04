Name:           nexus-memory
Version:        1.3.0
Release:        1%{?dist}
Summary:        Local-first zero-AI live sync & deterministic migration engine for AI coding Harnesses

License:        MIT
URL:            https://github.com/DestroyedTeam/NexusMemory
Requires:       python3 >= 3.11

%description
Nexus Memory v2 provides single-source-of-truth live session synchronization,
FIFO write-lock arbitration, Mode A WebDAV VFS, MCP process-pool multiplexing,
Pre-Flight Schema & GUI Guards, zero-downtime onboarding/detach, and the open
Declarative Adapter SDK across 25 AI agent Harnesses.

%install
mkdir -p %{buildroot}%{_bindir}
mkdir -p %{buildroot}%{_prefix}/lib/systemd/user
mkdir -p %{buildroot}%{_datadir}/nexus-memory/sdk
for b in nexus nexusd nexus-hook nexus-acp-proxy nexus-mcp-broker; do
  install -m 0755 %{_sourcedir}/bin/$b %{buildroot}%{_bindir}/$b
done
install -m 0644 %{_sourcedir}/systemd/nexusd.service %{buildroot}%{_prefix}/lib/systemd/user/nexusd.service
cp -R %{_sourcedir}/sdk/* %{buildroot}%{_datadir}/nexus-memory/sdk/

%files
%{_bindir}/nexus
%{_bindir}/nexusd
%{_bindir}/nexus-hook
%{_bindir}/nexus-acp-proxy
%{_bindir}/nexus-mcp-broker
%{_prefix}/lib/systemd/user/nexusd.service
%{_datadir}/nexus-memory/sdk/

%preun
# Non-destructive removal: NEVER deletes ~/.nexus-memory or user Harness histories!
exit 0
