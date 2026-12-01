SERVICES := \
	proxmox-datacenter-api.service \
	proxmox-datacenter-privileged-api.service \
	proxmox-datacenter-manager-banner.service \
	proxmox-datacenter-manager-daily-update.service \
	proxmox-datacenter-manager-daily-update.timer \

LINK_DROPIN := pdm-mac-address-policy.conf

.PHONY: all
all:

.PHONY: install
install: $(SERVICES) $(LINK_DROPIN)
	install -d $(DESTDIR)/usr/lib/systemd/system
	install -m 0644 $(SERVICES) $(DESTDIR)/usr/lib/systemd/system
	install -d $(DESTDIR)/usr/lib/systemd/network/99-default.link.d
	install -m 0644 $(LINK_DROPIN) $(DESTDIR)/usr/lib/systemd/network/99-default.link.d
