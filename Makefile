include /usr/share/dpkg/default.mk
include defines.mk

PACKAGE=proxmox-datacenter-manager
CRATENAME=proxmox-datacenter-manager

BUILDDIR ?= $(PACKAGE)-$(DEB_VERSION_UPSTREAM)
ORIG_SRC_TAR=$(PACKAGE)_$(DEB_VERSION_UPSTREAM).orig.tar.gz

DEB=$(PACKAGE)_$(DEB_VERSION)_$(DEB_HOST_ARCH).deb
DBG_DEB=$(PACKAGE)-dbgsym_$(DEB_VERSION)_$(DEB_HOST_ARCH).deb
CLIENT_DEB=$(PACKAGE)-client_$(DEB_VERSION)_$(DEB_HOST_ARCH).deb
CLIENT_DBG_DEB=$(PACKAGE)-client-dbgsym_$(DEB_VERSION)_$(DEB_HOST_ARCH).deb
DOC_DEB=$(PACKAGE)-docs_$(DEB_VERSION)_all.deb
# The UI is built from a separate source package; deb-ui moves its built deb
# next to the main debs at the top level. Pick it up opportunistically on
# upload, without making it a hard prerequisite of the main 'upload' target.
UI_DEB:=$(wildcard $(PACKAGE)-ui_*_$(DEB_HOST_ARCH).deb)
DSC=$(PACKAGE)_$(DEB_VERSION).dsc

CARGO ?= cargo
ifeq ($(BUILD_MODE), release)
CARGO_BUILD_ARGS += --release
COMPILEDIR := target/release
else
COMPILEDIR := target/debug
endif

COMPLETION_DIR := cli/completions

DESTDIR =

UI_DIR = ui

# TODO: finalize naming of binaries/services, e.g.:
# – full proxmox-datacenter-manager-XYZ prefix for all?
# - pdm-XYZ, would not matter for service binaries, but for user facing though.
#   If only to avoid overly long executables, we could include a `pdmc` convenience symlink.
# currently it's using "proxmox-datacenter" (like we have "proxmox-backup" as base for PBS), which
# does not really works as well for PDM..

USR_BIN := \
	proxmox-datacenter-manager-client \

USR_SBIN := \
	proxmox-datacenter-manager-admin \
	pdmAtoB \

SERVICE_BIN := \
	proxmox-datacenter-api \
	proxmox-datacenter-privileged-api \

# for those binaries that are for internal use and e.g. have no command-line completion
INTERNAL_SERVICE_BIN := \
	proxmox-datacenter-manager-banner \
	proxmox-datacenter-manager-daily-update \

COMPILED_BINS := \
	$(addprefix $(COMPILEDIR)/,$(USR_BIN) $(USR_SBIN) $(SERVICE_BIN) $(INTERNAL_SERVICE_BIN))

# pdmAtoB ignores its arguments, a completion would run all of its checks
COMPLETION_BIN := $(filter-out pdmAtoB,$(USR_BIN) $(USR_SBIN))

# completion helper get generated on build
BASH_COMPLETIONS := $(addsuffix .bash,$(COMPLETION_BIN))
ZSH_COMPLETIONS := $(addprefix _,$(COMPLETION_BIN))
SHELL_COMPLETION_FILES := $(addprefix $(COMPLETION_DIR)/,$(BASH_COMPLETIONS) $(ZSH_COMPLETIONS))

tests ?= --workspace

# Keep empty so dh_auto_test compiles workspace libs, server binaries, and tests in one Cargo run
# before dh_auto_install links the remaining CLI binaries.
all:

install: $(COMPILED_BINS) $(COMPILEDIR)/docgen $(SHELL_COMPLETION_FILES)
	install -dm755 $(DESTDIR)$(BINDIR)
	$(foreach i,$(USR_BIN), \
	    install -m755 $(COMPILEDIR)/$(i) $(DESTDIR)$(BINDIR)/ ;)
	install -dm755 $(DESTDIR)$(SBINDIR)
	$(foreach i,$(USR_SBIN), \
	    install -m755 $(COMPILEDIR)/$(i) $(DESTDIR)$(SBINDIR)/ ;)
	install -dm755 $(DESTDIR)$(LIBEXECDIR)/proxmox
	$(foreach i,$(SERVICE_BIN) $(INTERNAL_SERVICE_BIN), \
	    install -m755 $(COMPILEDIR)/$(i) $(DESTDIR)$(LIBEXECDIR)/proxmox/ ;)
	install -dm755 $(DESTDIR)$(BASHCOMPDIR)
	$(foreach i,$(BASH_COMPLETIONS), \
	    install -m644 $(COMPLETION_DIR)/$(i) $(DESTDIR)$(BASHCOMPDIR)/ ;)
	install -dm755 $(DESTDIR)$(ZSHCOMPDIR)
	$(foreach i,$(ZSH_COMPLETIONS), \
	    install -m644 $(COMPLETION_DIR)/$(i) $(DESTDIR)$(ZSHCOMPDIR)/ ;)
	$(MAKE) -C services install
	$(MAKE) -C docs install

$(COMPILED_BINS) $(COMPILEDIR)/docgen &:
	$(CARGO) build $(CARGO_BUILD_ARGS)


$(SHELL_COMPLETION_FILES): create-shell-completions
.PHONY: create-shell-completions
create-shell-completions:
	$(MAKE) -C $(COMPLETION_DIR) $(BASH_COMPLETIONS) $(ZSH_COMPLETIONS)

# make sure we build binaries before docs
docs: $(COMPILEDIR)/docgen

.PHONY: cargo-build
cargo-build:
	$(MAKE) $(COMPILED_BINS)

$(BUILDDIR):
	rm -rf $@ $@.tmp
	mkdir $@.tmp
	cp -a debian/ server/ services/ cli/ lib/ docs/ defines.mk Makefile Cargo.toml $@.tmp
	echo "git clone git://git.proxmox.com/git/$(PACKAGE).git\\ngit checkout $$(git rev-parse HEAD)" \
	    > $@.tmp/debian/SOURCE
	mv $@.tmp $@

$(ORIG_SRC_TAR): $(BUILDDIR)
	tar czf $(ORIG_SRC_TAR) --exclude="$(BUILDDIR)/debian" $(BUILDDIR)

.PHONY: deb
deb: deb-api deb-ui
deb-api: $(DEB)
$(DEB) $(DBG_DEB) $(CLIENT_DEB) $(CLIENT_DBG_DEB) $(DOC_DEB) &: $(BUILDDIR)
	cd $(BUILDDIR); dpkg-buildpackage -b -uc -us
	lintian $(DEB) $(CLIENT_DEB) $(DOC_DEB)

.PHONY: dsc
dsc:
	rm -rf $(DSC) $(BUILDDIR)
	$(MAKE) $(DSC)
	lintian $(DSC)

$(DSC): $(BUILDDIR) $(ORIG_SRC_TAR)
	cd $(BUILDDIR); dpkg-buildpackage -S -us -uc -d

sbuild: $(DSC)
	sbuild $(DSC)

.PHONY: upload upload-ui
# 'upload' ships the proxmox-datacenter-manager source's main, client, docs and
# dbgsym debs, and additionally the UI deb if one is sitting at the top level
# from a prior 'deb-ui' / 'deb' build. The UI is a separate source package, so
# 'upload-ui' uploads just the UI source on its own when only that was built.
upload: UPLOAD_DIST ?= $(DEB_DISTRIBUTION)
upload: $(DEB) $(DBG_DEB) $(CLIENT_DEB) $(CLIENT_DBG_DEB) $(DOC_DEB)
	tar cf - $(DEB) $(DBG_DEB) $(CLIENT_DEB) $(CLIENT_DBG_DEB) $(DOC_DEB) $(UI_DEB) |ssh -X repoman@repo.proxmox.com -- upload --product pdm --dist $(UPLOAD_DIST) --arch $(DEB_HOST_ARCH)

upload-ui:
	$(MAKE) -C $(UI_DIR) upload

.PHONY: clean clean-deb distclean
distclean: clean
clean: clean-deb
	$(CARGO) clean
	$(MAKE) -C docs clean
	$(MAKE) -C $(COMPLETION_DIR) clean
	if [ -d $(UI_DIR) ]; then $(MAKE) -C $(UI_DIR) clean; fi

clean-deb:
	rm -rf $(PACKAGE)-[0-9]*/ build/
	rm -f *.deb *.changes *.dsc *.tar.* *.buildinfo *.build .do-cargo-build

.PHONY: dinstall
dinstall: deb
	dpkg -i $(DEB)

.PHONY: deb-ui
deb-ui: $(UI_DIR)
	$(MAKE) -C $(UI_DIR) deb
	mv $(UI_DIR)/proxmox-datacenter-manager-ui*.deb .

.PHONY: dsc-ui
dsc-ui: $(UI_DIR)
	$(MAKE) -C $(UI_DIR) dsc
	dcmd mv $(UI_DIR)/proxmox-datacenter-manager-ui*.dsc .

.PHONY: test
test:
	$(CARGO) test $(tests) $(CARGO_BUILD_ARGS)

.PHONY: tidy
tidy:
	$(CARGO) fmt
	$(MAKE) -C $(UI_DIR) tidy

