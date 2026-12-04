Name:           nexus-memory-system
Version:        1.4.1
Release:        1%{?dist}
Summary:        Local-first zero-AI live sync & lock coordinator engine for AI coding Harnesses

License:        MIT
URL:            https://github.com/DestroyedTeam/NexusMemory
Requires:       python3 >= 3.11

%description
Nexus Memory System provides single-source-of-truth live session synchronization,
FIFO write-lock arbitration, Mode A WebDAV VFS, MCP process-pool multiplexing,
Pre-Flight Schema & GUI Guards, zero-downtime onboarding/detach, and the open
Declarative Adapter SDK across 25 AI agent Harnesses.

%install
mkdir -p %{buildroot}%{_bindir}
mkdir -p %{buildroot}%{_prefix}/lib/systemd/user
mkdir -p %{buildroot}%{_datadir}/nexus-memory-system/sdk
for b in nexus-memory-system nms nexus-memory-systemd nmsd nms-hook nms-acp-proxy nms-mcp-broker; do
  install -m 0755 %{_sourcedir}/bin/$b %{buildroot}%{_bindir}/$b
done
install -m 0644 %{_sourcedir}/systemd/nexus-memory-systemd.service %{buildroot}%{_prefix}/lib/systemd/user/nexus-memory-systemd.service
cp -R %{_sourcedir}/sdk/* %{buildroot}%{_datadir}/nexus-memory-system/sdk/

%files
%{_bindir}/nexus-memory-system
%{_bindir}/nms
%{_bindir}/nexus-memory-systemd
%{_bindir}/nmsd
%{_bindir}/nms-hook
%{_bindir}/nms-acp-proxy
%{_bindir}/nms-mcp-broker
%{_prefix}/lib/systemd/user/nexus-memory-systemd.service
%{_datadir}/nexus-memory-system/sdk/

%preun
# Non-destructive removal: NEVER deletes ~/.nexus-memory-system or user Harness histories!
exit 0
