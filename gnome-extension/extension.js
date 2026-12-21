import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import St from 'gi://St';

import {Extension, gettext as _} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const BUS_NAME = 'org.bridgeway.Daemon1';
const OBJECT_PATH = '/org/bridgeway/Daemon';
const INTERFACE = 'org.bridgeway.Daemon1';

export default class BridgewayExtension extends Extension {
    enable() {
        this._enabled = true;
        this._sessions = new Map();
        this._incomingOffers = new Map();
        this._incomingOfferRevision = 0;
        this._resolvedIncomingOffers = new Map();
        this._incomingRefreshes = 0;
        this._peerNames = new Map();
        this._pendingSignals = new Map();
        this._pendingInputStatus = new Map();
        this._pendingStarts = new Map();
        this._ucEnabled = false;
        this._proxy = null;
        this._proxyPromise = null;
        this._signalId = 0;

        this._indicator = new PanelMenu.Button(0.0, _('Bridgeway'));
        this._indicator.add_child(new St.Icon({
            gicon: Gio.icon_new_for_string(`${this.path}/icons/cast-symbolic.svg`),
            style_class: 'system-status-icon',
        }));

        this._ucToggle = new PopupMenu.PopupMenuItem(_('Enable Universal Control'));
        this._ucToggle.connect('activate', () => this._toggleUniversalControl());
        this._indicator.menu.addMenuItem(this._ucToggle);

        this._shareMenu = new PopupMenu.PopupSubMenuMenuItem(_('Share a Window…'));
        this._shareMenu.menu.addMenuItem(new PopupMenu.PopupMenuItem(_('Loading devices…')));
        this._indicator.menu.connect('open-state-changed', (_menu, open) => {
            if (open)
                this._refreshIncomingOffers();
        });
        this._shareMenu.menu.connect('open-state-changed', (_menu, open) => {
            if (open)
                this._refreshPeers();
        });
        this._indicator.menu.addMenuItem(this._shareMenu);
        this._incomingSeparatorBefore = new PopupMenu.PopupSeparatorMenuItem();
        this._indicator.menu.addMenuItem(this._incomingSeparatorBefore);
        this._incomingSection = new PopupMenu.PopupMenuSection();
        this._indicator.menu.addMenuItem(this._incomingSection);
        this._incomingSeparatorAfter = new PopupMenu.PopupSeparatorMenuItem();
        this._indicator.menu.addMenuItem(this._incomingSeparatorAfter);
        this._activeSection = new PopupMenu.PopupMenuSection();
        this._indicator.menu.addMenuItem(this._activeSection);
        this._rebuildIncomingMenu();
        this._rebuildActiveMenu();
        Main.panel.addToStatusArea(this.uuid, this._indicator);

        this._connectProxy().catch(error => {
            console.debug(`Bridgeway: D-Bus is not ready yet: ${error.message}`);
        }).then(() => {
            this._refreshUniversalControl();
        });
    }

    disable() {
        if (this._proxy) {
            this._call('SetInputControlEnabled', new GLib.Variant('(b)', [false])).catch(() => {});
        }
        this._enabled = false;
        for (const [sessionId, session] of this._sessions) {
            this._restoreSource(session);
            this._call('StopSession', new GLib.Variant('(s)', [sessionId])).catch(() => {});
        }
        this._sessions.clear();
        this._incomingOffers.clear();
        this._resolvedIncomingOffers.clear();
        this._peerNames.clear();
        this._pendingSignals.clear();
        this._pendingInputStatus.clear();
        this._pendingStarts.clear();

        if (this._proxy && this._signalId)
            this._proxy.disconnect(this._signalId);
        this._proxy = null;
        this._proxyPromise = null;
        this._indicator?.destroy();
        this._indicator = null;
    }

    async _connectProxy() {
        if (this._proxy)
            return this._proxy;
        if (this._proxyPromise)
            return this._proxyPromise;

        this._proxyPromise = new Promise((resolve, reject) => {
            Gio.DBusProxy.new_for_bus(
                Gio.BusType.SESSION,
                Gio.DBusProxyFlags.NONE,
                null,
                BUS_NAME,
                OBJECT_PATH,
                INTERFACE,
                null,
                (source, result) => {
                    try {
                        this._proxy = Gio.DBusProxy.new_for_bus_finish(result);
                        this._signalId = this._proxy.connect(
                            'g-signal',
                            (_proxy, _sender, name, parameters) => this._onSignal(name, parameters)
                        );
                        resolve(this._proxy);
                    } catch (error) {
                        this._proxyPromise = null;
                        reject(error);
                    }
                }
            );
        });
        return this._proxyPromise;
    }

    async _call(method, parameters = null) {
        const proxy = await this._connectProxy();
        return new Promise((resolve, reject) => {
            proxy.call(method, parameters, Gio.DBusCallFlags.NONE, -1, null, (source, result) => {
                try {
                    resolve(source.call_finish(result));
                } catch (error) {
                    reject(error);
                }
            });
        });
    }

    async _refreshPeers() {
        if (!this._enabled)
            return;
        const menus = [this._shareMenu.menu];
        for (const menu of menus)
            menu.removeAll();
        try {
            const reply = await this._call('GetAccountDevices');
            if (!this._enabled)
                return;
            const rows = reply.deep_unpack()[0];
            this._peerNames = new Map(rows.map(([deviceId, name]) => [deviceId, name]));
            const peers = rows
                .map(([deviceId, name, online]) => ({deviceId, name, online}))
                .filter(peer => peer.online);
            if (peers.length === 0) {
                for (const menu of menus)
                    menu.addMenuItem(new PopupMenu.PopupMenuItem(_('No trusted PCs online')));
                return;
            }

            for (const peer of peers) {
                const windowItem = new PopupMenu.PopupMenuItem(peer.name || peer.deviceId);
                windowItem.connect('activate', () => this._startCast(peer));
                this._shareMenu.menu.addMenuItem(windowItem);
            }
        } catch (error) {
            if (!this._enabled)
                return;
            for (const menu of menus)
                menu.addMenuItem(new PopupMenu.PopupMenuItem(_('Bridgeway daemon unavailable')));
            this._notify(_('Could not list Bridgeway PCs'), error.message);
        }
    }

    async _refreshUniversalControl() {
        if (!this._enabled)
            return;
        try {
            const reply = await this._call('GetInputControlEnabled');
            if (!this._enabled)
                return;
            this._ucEnabled = reply.deep_unpack()[0];
            this._ucToggle.label.set_text(
                this._ucEnabled ? _('Disable Universal Control') : _('Enable Universal Control')
            );
        } catch (error) {
            console.debug(`Bridgeway: could not read Universal Control state: ${error.message}`);
        }
    }

    async _toggleUniversalControl() {
        if (!this._enabled)
            return;
        const enabled = !this._ucEnabled;
        this._ucToggle.label.set_text(_('Updating Universal Control…'));
        try {
            const reply = await this._call(
                'SetInputControlEnabled',
                new GLib.Variant('(b)', [enabled])
            );
            this._ucEnabled = reply.deep_unpack()[0];
            await this._refreshUniversalControl();
        } catch (error) {
            this._notify(_('Could not update Universal Control'), error.message);
            await this._refreshUniversalControl();
        }
    }

    async _refreshIncomingOffers() {
        if (!this._enabled)
            return;
        const revision = this._incomingOfferRevision;
        this._incomingRefreshes++;
        try {
            const reply = await this._call('GetPendingCastOffers');
            if (!this._enabled)
                return;
            const rows = reply.deep_unpack()[0];
            const offers = new Map(rows.map(([sessionId, fromDevice, title, width, height]) => [
                sessionId,
                {sessionId, fromDevice, title, width, height},
            ]));
            if (revision !== this._incomingOfferRevision) {
                for (const [sessionId, resolvedAt] of this._resolvedIncomingOffers) {
                    if (resolvedAt > revision)
                        offers.delete(sessionId);
                }
                for (const [sessionId, offer] of this._incomingOffers) {
                    if (!offers.has(sessionId))
                        offers.set(sessionId, offer);
                }
            }
            this._incomingOffers = offers;
            this._rebuildIncomingMenu();
        } catch (error) {
            console.warn(`Bridgeway: could not refresh incoming cast offers: ${error.message}`);
        } finally {
            this._incomingRefreshes--;
            if (this._incomingRefreshes === 0)
                this._resolvedIncomingOffers.clear();
        }
    }

    async _startCast(peer) {
        const source = global.display.focus_window;
        if (!source) {
            this._notify(_('No window selected'), _('Focus the window you want to share, then try again.'));
            return;
        }

        const bufferRect = source.get_buffer_rect();
        const contentRect = source.get_client_content_rect();
        const monitorIndex = source.get_monitor();
        const monitorScale = monitorIndex >= 0
            ? global.display.get_monitor_scale(monitorIndex)
            : 1;
        const captureScale = Math.max(1, Math.ceil(monitorScale));
        const bufferLeft = Math.round(bufferRect.x * captureScale);
        const bufferTop = Math.round(bufferRect.y * captureScale);
        const bufferWidth = Math.round(bufferRect.width * captureScale);
        const bufferHeight = Math.round(bufferRect.height * captureScale);
        const contentLeft = Math.round(contentRect.x * captureScale);
        const contentTop = Math.round(contentRect.y * captureScale);
        const captureWidth = Math.max(1, Math.round(contentRect.width * captureScale));
        const captureHeight = Math.max(1, Math.round(contentRect.height * captureScale));
        const cropLeft = Math.max(0, contentLeft - bufferLeft);
        const cropTop = Math.max(0, contentTop - bufferTop);
        const cropRight = Math.max(0, bufferWidth - (cropLeft + captureWidth));
        const cropBottom = Math.max(0, bufferHeight - (cropTop + captureHeight));
        const title = this._shortWindowTitle(source);
        const rect = source.get_frame_rect();
        this._pendingStarts.set(
            peer.deviceId,
            (this._pendingStarts.get(peer.deviceId) ?? 0) + 1
        );
        try {
            const reply = await this._call(
                'CastWindowWithCrop',
                new GLib.Variant('(ssuuuuuu)', [
                    peer.deviceId,
                    title,
                    captureWidth,
                    captureHeight,
                    cropLeft,
                    cropTop,
                    cropRight,
                    cropBottom,
                ])
            );
            const [sessionId] = reply.deep_unpack();
            if (!this._enabled) {
                this._call('StopSession', new GLib.Variant('(s)', [sessionId])).catch(() => {});
                return;
            }
            const session = {
                kind: 'window',
                role: 'source',
                source,
                title,
                peerName: peer.name || peer.deviceId,
                minimizedByUs: false,
            };
            this._sessions.set(sessionId, session);
            this._rebuildActiveMenu();

            const earlySignal = this._pendingSignals.get(sessionId);
            if (earlySignal) {
                this._pendingSignals.delete(sessionId);
                this._applySessionState(sessionId, earlySignal.state);
            }
            const earlyInputStatus = this._pendingInputStatus.get(sessionId);
            if (earlyInputStatus) {
                this._pendingInputStatus.delete(sessionId);
                this._showInputStatus(earlyInputStatus.keyboard, earlyInputStatus.pointer, earlyInputStatus.detail);
            }
        } catch (error) {
            this._notify(_('Could not start window cast'), error.message);
        } finally {
            const pending = this._pendingStarts.get(peer.deviceId) ?? 0;
            if (pending <= 1)
                this._pendingStarts.delete(peer.deviceId);
            else
                this._pendingStarts.set(peer.deviceId, pending - 1);
        }
    }

    _onSignal(name, parameters) {
        if (!this._enabled)
            return;
        const values = parameters.deep_unpack();
        if (name === 'DeviceStatusChanged') {
            if (this._shareMenu.menu.isOpen)
                this._refreshPeers();
            return;
        }
        if (name === 'InputControlChanged') {
            this._refreshUniversalControl();
            return;
        }
        if (name === 'IncomingCastOffered') {
            const [sessionId, fromDevice, title, width, height] = values;
            this._incomingOffers.set(sessionId, {sessionId, fromDevice, title, width, height});
            this._incomingOfferRevision++;
            this._resolvedIncomingOffers.delete(sessionId);
            this._rebuildIncomingMenu();
            const peerName = this._peerNames.get(fromDevice) || fromDevice;
            this._notify(
                _('Incoming window cast'),
                `${peerName} wants to share “${title}”. Open Bridgeway to accept or decline.`
            );
            return;
        }
        if (name === 'IncomingCastStarted') {
            const [sessionId, fromDevice, title] = values;
            this._incomingOffers.delete(sessionId);
            this._markOfferResolved(sessionId);
            this._sessions.set(sessionId, {
                kind: 'window',
                role: 'receiver',
                title,
                peerName: this._peerNames.get(fromDevice) || fromDevice,
                minimizedByUs: false,
            });
            this._rebuildIncomingMenu();
            this._rebuildActiveMenu();
            return;
        }
        if (name === 'CastInputStatus') {
            const [sessionId, deviceId, keyboard, pointer, detail] = values;
            const status = {keyboard, pointer, detail};
            if (this._sessions.has(sessionId))
                this._showInputStatus(keyboard, pointer, detail);
            else if ((this._pendingStarts.get(deviceId) ?? 0) > 0)
                this._pendingInputStatus.set(sessionId, status);
            return;
        }
        if (name !== 'CastSessionChanged')
            return;

        const [sessionId, deviceId, state] = values;
        if (state === 'stopped' || state === 'rejected') {
            if (this._incomingOffers.delete(sessionId)) {
                this._markOfferResolved(sessionId);
                this._rebuildIncomingMenu();
            }
        }
        if (!this._sessions.has(sessionId)) {
            if ((this._pendingStarts.get(deviceId) ?? 0) > 0)
                this._pendingSignals.set(sessionId, {state});
            return;
        }
        this._applySessionState(sessionId, state);
    }

    _applySessionState(sessionId, state) {
        const session = this._sessions.get(sessionId);
        if (!session)
            return;

        if (state === 'active') {
            if (session.role === 'source' && session.kind === 'window' &&
                session.source && !session.source.minimized) {
                session.source.minimize();
                session.minimizedByUs = true;
            }
            if (session.role === 'receiver') {
                this._notify(
                    _('Viewing shared window'),
                    `${session.peerName} is sharing “${session.title}”.`
                );
            } else {
                this._notify(_('Window shared'), _('The receiver accepted the cast.'));
            }
        } else if (state === 'stopped') {
            this._restoreSource(session);
            this._sessions.delete(sessionId);
            this._rebuildActiveMenu();
        }
    }

    _showInputStatus(keyboard, pointer, detail) {
        const available = keyboard || pointer;
        this._notify(
            available ? _('Remote input available') : _('Remote input unavailable'),
            detail
        );
    }

    _markOfferResolved(sessionId) {
        this._incomingOfferRevision++;
        this._resolvedIncomingOffers.set(sessionId, this._incomingOfferRevision);
    }

    _restoreSource(session) {
        if (!session.minimizedByUs || !session.source)
            return;
        try {
            if (session.source.minimized)
                session.source.unminimize();
        } catch (error) {
            console.debug(`Bridgeway: could not restore source window: ${error.message}`);
        }
        session.minimizedByUs = false;
    }

    _rebuildActiveMenu() {
        this._activeSection.removeAll();
        if (this._sessions.size === 0) {
            this._updateMenuVisibility();
            return;
        }

        for (const [sessionId, session] of this._sessions) {
            const action = session.role === 'receiver' ? _('Stop viewing') : _('Stop sharing');
            const label = `${action} “${session.title}” → ${session.peerName}`;
            const item = new PopupMenu.PopupMenuItem(label);
            item.connect('activate', () => {
                this._call('StopSession', new GLib.Variant('(s)', [sessionId])).catch(error => {
                    this._restoreSource(session);
                    this._sessions.delete(sessionId);
                    this._rebuildActiveMenu();
                    this._notify(_('Could not stop window cast'), error.message);
                });
            });
            this._activeSection.addMenuItem(item);
        }
        this._updateMenuVisibility();
    }

    _rebuildIncomingMenu() {
        this._incomingSection.removeAll();
        if (this._incomingOffers.size === 0) {
            this._updateMenuVisibility();
            return;
        }

        for (const [sessionId, offer] of this._incomingOffers) {
            const peerName = this._peerNames.get(offer.fromDevice) || offer.fromDevice;
            const request = new PopupMenu.PopupSubMenuMenuItem(
                `${peerName}: “${offer.title}” (${offer.width}×${offer.height})`
            );
            const accept = new PopupMenu.PopupMenuItem(_('Accept'));
            accept.connect('activate', () => this._respondToOffer(sessionId, true));
            const decline = new PopupMenu.PopupMenuItem(_('Decline'));
            decline.connect('activate', () => this._respondToOffer(sessionId, false));
            request.menu.addMenuItem(accept);
            request.menu.addMenuItem(decline);
            this._incomingSection.addMenuItem(request);
        }
        this._updateMenuVisibility();
    }

    _updateMenuVisibility() {
        const hasIncomingOffers = this._incomingOffers.size > 0;
        const hasActiveCasts = this._sessions.size > 0;
        this._incomingSeparatorBefore.actor.visible = hasIncomingOffers;
        this._incomingSection.actor.visible = hasIncomingOffers;
        this._incomingSeparatorAfter.actor.visible = hasIncomingOffers && hasActiveCasts;
        this._activeSection.actor.visible = hasActiveCasts;
    }

    async _respondToOffer(sessionId, accept) {
        if (!this._incomingOffers.has(sessionId))
            return;
        try {
            await this._call(
                accept ? 'AcceptCast' : 'RejectCast',
                new GLib.Variant('(s)', [sessionId])
            );
            this._incomingOffers.delete(sessionId);
            this._markOfferResolved(sessionId);
            this._rebuildIncomingMenu();
        } catch (error) {
            this._notify(
                accept ? _('Could not accept window cast') : _('Could not decline window cast'),
                error.message
            );
            this._refreshIncomingOffers();
        }
    }

    _shortWindowTitle(source) {
        const appName = Shell.WindowTracker.get_default()
            .get_window_app(source)
            ?.get_name()
            ?.trim();
        if (appName)
            return appName;
        const wmClass = source.get_wm_class()?.trim();
        if (wmClass)
            return wmClass;
        return source.get_title()?.trim() || _('Shared window');
    }

    _notify(title, message) {
        Main.notify(title, message);
    }
}
