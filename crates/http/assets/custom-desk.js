/* Anri Desk — custom workspace shell.
 *
 * Reads workspace metadata injected by the Rust handler and renders:
 *  - the workspace sidebar
 *  - workspace pages built from content blocks / shortcuts / card groups
 *  - read-only DocType lists
 *  - document forms for System Manager / SQL Executor users only
 *
 * All user-supplied values are escaped before being interpolated into HTML.
 */
(function () {
  'use strict';

  var boot = window.__DESK__ || {};
  var pages = Array.isArray(boot.workspaces)
    ? boot.workspaces
    : (boot.workspaces && Array.isArray(boot.workspaces.pages) ? boot.workspaces.pages : []);
  var canManageForms = !!boot.can_manage_forms;
  var user = boot.user || { name: 'Guest', full_name: 'Guest' };

  var visiblePages = pages.filter(function (page) {
    return !Number(page.is_hidden);
  });
  if (visiblePages.length) pages = visiblePages;

  var LAYOUT_TYPES = {
    'Section Break': 1,
    'Column Break': 1,
    'Tab Break': 1,
    'Fold': 1,
    'Heading': 1
  };
  var LONG_TYPES = {
    'Text': 1,
    'Small Text': 1,
    'Long Text': 1,
    'Text Editor': 1,
    'Code': 1,
    'JSON': 1,
    'Markdown': 1,
    'Table': 1,
    'Table MultiSelect': 1
  };

  var metaCache = {};
  var childRows = {};
  var childMetas = {};
  var searchIndex = [];
  var docRoutes = {};
  var currentRows = [];
  var currentColumns = [];

  var mainEl;
  var sidebarEl;
  var contextEl;

  /* ------------------------------------------------------------ helpers */

  function esc(value) {
    return String(value == null ? '' : value).replace(/[&<>"']/g, function (ch) {
      return {
        '&': '&amp;',
        '<': '&lt;',
        '>': '&gt;',
        '"': '&quot;',
        "'": '&#39;'
      }[ch];
    });
  }

  function slug(value) {
    return String(value == null ? '' : value)
      .trim()
      .toLowerCase()
      .replace(/\s+/g, '-');
  }

  function unslug(value) {
    return String(value || '')
      .replace(/-/g, ' ')
      .replace(/\b\w/g, function (c) {
        return c.toUpperCase();
      });
  }

  function eq(a, b) {
    return String(a == null ? '' : a).toLowerCase() ===
      String(b == null ? '' : b).toLowerCase();
  }

  function textOf(html) {
    var node = document.createElement('div');
    node.innerHTML = String(html || '');
    return (node.textContent || '').trim();
  }

  function firstLetter(value) {
    var match = String(value || '').match(/[A-Za-z0-9]/);
    return match ? match[0].toUpperCase() : '•';
  }

  function tag(label) {
    var node = document.createElement('div');
    node.innerHTML = label;
    return (node.textContent || '').trim();
  }

  function toast(message, kind) {
    var wrap = document.getElementById('toasts');
    if (!wrap) return;
    var el = document.createElement('div');
    el.className = 'toast' + (kind === 'error' ? ' error' : '');
    el.textContent = message;
    wrap.appendChild(el);
    window.setTimeout(function () {
      el.remove();
    }, 4200);
  }

  /* --------------------------------------------------------------- API */

  function request(path, options) {
    options = options || {};
    var headers = {
      Accept: 'application/json'
    };
    if (options.body) headers['Content-Type'] = 'application/json';
    if (boot.csrf_token) headers['X-Frappe-CSRF-Token'] = boot.csrf_token;
    if (options.headers) {
      Object.keys(options.headers).forEach(function (key) {
        headers[key] = options.headers[key];
      });
    }

    return fetch(path, {
      method: options.method || 'GET',
      credentials: 'same-origin',
      headers: headers,
      body: options.body
    }).then(function (response) {
      return response.text().then(function (text) {
        var data = {};
        if (text) {
          try {
            data = JSON.parse(text);
          } catch (err) {
            data = { error: text };
          }
        }
        if (!response.ok) {
          var message = data.error || data.message || data.exc || response.statusText;
          throw new Error(String(message || 'Request failed'));
        }
        return data;
      });
    });
  }

  function apiGet(path) {
    return request(path);
  }

  function apiPost(path, body) {
    return request(path, { method: 'POST', body: JSON.stringify(body || {}) });
  }

  function apiPut(path, body) {
    return request(path, { method: 'PUT', body: JSON.stringify(body || {}) });
  }

  function apiDelete(path) {
    return request(path, { method: 'DELETE' });
  }

  /* ---------------------------------------------------------- navigation */

  function go(path) {
    if (window.location.pathname === path) {
      render();
      return;
    }
    window.history.pushState({}, '', path);
    render();
  }

  function fullGo(path) {
    window.location.href = path;
  }

  function findWorkspace(value) {
    var wanted = slug(value);
    for (var i = 0; i < pages.length; i++) {
      var page = pages[i];
      if (
        slug(page.name) === wanted ||
        slug(page.title) === wanted ||
        slug(page.label) === wanted
      ) {
        return page;
      }
    }
    return null;
  }

  function defaultWorkspace() {
    return pages.length ? pages[0] : null;
  }

  function workspaceForDoctype(doctype) {
    var found = null;
    pages.forEach(function (page) {
      if (found) return;
      var links = (page.links || []).concat(page.shortcuts || []);
      for (var i = 0; i < links.length; i++) {
        var link = links[i];
        if (eq(link.link_to, doctype)) {
          found = page;
          return;
        }
      }
    });
    return found;
  }

  function linkType(link) {
    return link.link_type || link.type || '';
  }

  function linkTarget(link) {
    var type = linkType(link);
    var target = link.link_to || link.label || '';
    if (type === 'URL' || type === 'External') {
      var url = link.external_link || link.url || target;
      return /^(https?:|mailto:|\/)/i.test(url) ? url : null;
    }
    if (type === 'Page') {
      return '/desk-classic/' + slug(target);
    }
    if (type === 'Report') {
      return '/desk-classic/query-report/' + slug(target);
    }
    if (type === 'DocType' || type === 'Workspace') {
      return '/desk/' + slug(target);
    }
    return null;
  }

  function linkIsFullPage(link) {
    var type = linkType(link);
    return type === 'Page' || type === 'Report';
  }

  function linkHrefAttr(link) {
    var href = linkTarget(link);
    if (!href) return '';
    return 'href="' + esc(href) + '"' + (linkIsFullPage(link) ? ' data-full="1"' : '');
  }

  function navClick(event, link) {
    var href = linkTarget(link);
    if (!href) return;
    event.preventDefault();
    if (linkIsFullPage(link)) {
      fullGo(href);
    } else {
      go(href);
    }
  }

  function resolveRoute() {
    var raw = window.location.pathname || '/desk';
    var rest = raw.indexOf('/desk') === 0 ? raw.slice(5) : '';
    rest = rest.replace(/^\/+|\/+$/g, '');

    if (!rest) {
      return { type: 'workspace', workspace: defaultWorkspace() };
    }

    var encodedParts = rest.split('/');
    var parts = encodedParts.map(function (part) {
      try {
        return decodeURIComponent(part);
      } catch (err) {
        return part;
      }
    });
    var first = parts[0];

    // The configured custom home page is `/desk/desktop` (Frappe's Desktop
    // page). In the custom shell that means "show the default workspace".
    if (first === 'desktop' && parts.length === 1) {
      return { type: 'workspace', workspace: defaultWorkspace() };
    }

    var workspace = findWorkspace(first);
    if (workspace) {
      return { type: 'workspace', workspace: workspace };
    }

    var known = docRoutes[first.toLowerCase()];
    var doctype = known || unslug(first);

    if (parts.length === 1) {
      return { type: 'list', doctype: doctype, known: !!known };
    }

    return {
      type: 'form',
      doctype: doctype,
      name: parts.slice(1).join('/')
    };
  }

  /* -------------------------------------------------------------- shell */

  function buildShell() {
    document.body.innerHTML =
      '<div class="shell">' +
        '<header class="topbar">' +
          '<div class="topbar-left">' +
            '<div class="search" id="search">' +
              '<input id="search-input" type="text" autocomplete="off" spellcheck="false" placeholder="Search or type a command" aria-label="Search">' +
              '<div class="search-results" id="search-results"></div>' +
            '</div>' +
          '</div>' +
          '<div class="topbar-right">' +
            '<span class="top-context" id="top-context"></span>' +
            '<div class="top-user" id="top-user">' +
              '<button type="button" id="user-button">' + esc(user.full_name || user.name) + '</button>' +
              '<div class="top-menu" id="user-menu">' +
                '<a href="/logout">Sign out</a>' +
              '</div>' +
            '</div>' +
          '</div>' +
        '</header>' +
        '<div class="body">' +
          '<aside class="sidebar" id="sidebar"></aside>' +
          '<main class="main"><div class="main-inner" id="main"></div></main>' +
        '</div>' +
      '</div>' +
      '<div class="toast-wrap" id="toasts"></div>';

    mainEl = document.getElementById('main');
    sidebarEl = document.getElementById('sidebar');
    contextEl = document.getElementById('top-context');

    var userButton = document.getElementById('user-button');
    var userMenu = document.getElementById('user-menu');
    if (userButton && userMenu) {
      userButton.addEventListener('click', function (event) {
        event.stopPropagation();
        userMenu.classList.toggle('open');
      });
      document.addEventListener('click', function () {
        userMenu.classList.remove('open');
      });
    }

    var input = document.getElementById('search-input');
    if (input) {
      input.addEventListener('input', renderSearchResults);
      input.addEventListener('keydown', function (event) {
        if (event.key === 'Escape') {
          closeSearch();
          input.blur();
        }
      });
    }
    document.addEventListener('click', function (event) {
      var search = document.getElementById('search');
      if (search && !search.contains(event.target)) closeSearch();
    });
    document.addEventListener('keydown', function (event) {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        if (input) input.focus();
      }
    });
  }

  function buildSearchIndex() {
    var seen = {};
    function add(label, kind, href, full) {
      if (!label || !href) return;
      var key = label + '|' + href;
      if (seen[key]) return;
      seen[key] = true;
      searchIndex.push({ label: label, kind: kind, href: href, full: !!full });
    }

    pages.forEach(function (page) {
      add(page.title || page.label || page.name, 'Workspace', '/desk/' + slug(page.name), false);
      (page.links || []).forEach(function (link) {
        if ((link.type || '') === 'Card Break') return;
        add(link.label || link.link_to, linkType(link) || 'Link', linkTarget(link), linkIsFullPage(link));
      });
      (page.shortcuts || []).forEach(function (shortcut) {
        add(shortcut.label || shortcut.link_to, shortcut.type || 'Shortcut', linkTarget(shortcut), linkIsFullPage(shortcut));
      });
    });
  }

  function buildDocRoutes() {
    function add(link) {
      var type = linkType(link);
      if ((type === 'DocType' || type === 'Report') && link.link_to) {
        docRoutes[slug(link.link_to)] = link.link_to;
      }
    }
    pages.forEach(function (page) {
      (page.links || []).forEach(add);
      (page.shortcuts || []).forEach(add);
    });
  }

  function renderSidebar(activeWorkspace, activeDoctype) {
    if (!sidebarEl) return;
    var html = '<p class="sidebar-label">Workspaces</p>';
    pages.forEach(function (page) {
      var active = activeWorkspace && page.name === activeWorkspace.name;
      if (!active && activeDoctype) {
        var owner = workspaceForDoctype(activeDoctype);
        active = owner && owner.name === page.name;
      }
      html +=
        '<a class="ws-item' + (active ? ' active' : '') + '" href="/desk/' + esc(slug(page.name)) + '" data-route="' + esc(slug(page.name)) + '">' +
          '<span class="ws-dot"></span>' +
          '<span>' + esc(page.label || page.title || page.name) + '</span>' +
        '</a>';
    });
    sidebarEl.innerHTML = html;
  }

  function setContext(title) {
    if (contextEl) contextEl.textContent = title || '';
    document.title = title ? title + ' · Desk' : 'Desk';
  }

  /* ----------------------------------------------------------- search UI */

  function closeSearch() {
    var results = document.getElementById('search-results');
    if (results) {
      results.classList.remove('open');
      results.innerHTML = '';
    }
  }

  function renderSearchResults() {
    var input = document.getElementById('search-input');
    var results = document.getElementById('search-results');
    if (!input || !results) return;

    var query = input.value.trim().toLowerCase();
    if (!query) {
      closeSearch();
      return;
    }

    var matches = searchIndex.filter(function (item) {
      return item.label.toLowerCase().indexOf(query) !== -1 ||
        item.kind.toLowerCase().indexOf(query) !== -1;
    }).slice(0, 10);

    if (!matches.length) {
      results.innerHTML = '<div class="search-empty">No matching workspaces or links.</div>';
      results.classList.add('open');
      return;
    }

    results.innerHTML = matches.map(function (item, index) {
      return '<div class="search-result" data-index="' + index + '">' +
        '<span>' + esc(item.label) + '</span>' +
        '<small>' + esc(item.kind) + '</small>' +
      '</div>';
    }).join('');
    results.classList.add('open');

    Array.prototype.forEach.call(results.querySelectorAll('.search-result'), function (row) {
      row.addEventListener('click', function () {
        var item = matches[Number(row.getAttribute('data-index'))];
        closeSearch();
        input.value = '';
        if (item.full) fullGo(item.href);
        else go(item.href);
      });
    });
  }

  /* ---------------------------------------------------- workspace model */

  function parseContent(workspace) {
    if (!workspace || !workspace.content) return [];
    if (Array.isArray(workspace.content)) return workspace.content;
    try {
      var parsed = JSON.parse(workspace.content);
      return Array.isArray(parsed) ? parsed : [];
    } catch (err) {
      return [];
    }
  }

  function shortcutFor(workspace, name) {
    var shortcuts = workspace.shortcuts || [];
    for (var i = 0; i < shortcuts.length; i++) {
      if (eq(shortcuts[i].label, name) || eq(shortcuts[i].name, name) || eq(shortcuts[i].link_to, name)) {
        return shortcuts[i];
      }
    }
    var links = workspace.links || [];
    for (var j = 0; j < links.length; j++) {
      if ((links[j].type || '') !== 'Card Break' &&
          (eq(links[j].label, name) || eq(links[j].name, name) || eq(links[j].link_to, name))) {
        return links[j];
      }
    }
    return null;
  }

  function cardGroups(workspace) {
    var groups = [];
    var current = null;
    (workspace.links || []).forEach(function (link) {
      if ((link.type || '') === 'Card Break') {
        current = { label: link.label, name: link.name, links: [], link_count: link.link_count || 0 };
        groups.push(current);
      } else if (current && (link.type || '') !== 'Card Break') {
        current.links.push(link);
      }
    });
    return groups;
  }

  function buildWorkspaceModel(workspace) {
    var blocks = parseContent(workspace);
    var header = '';
    var descriptions = [];
    var shortcuts = [];
    var cards = [];
    var groups = cardGroups(workspace);
    var seenShortcuts = {};
    var seenCards = {};

    blocks.forEach(function (block) {
      var data = block.data || {};
      if (block.type === 'header') {
        var heading = textOf(data.text);
        if (heading && !header) header = heading;
      } else if (block.type === 'paragraph') {
        var paragraph = textOf(data.text);
        if (paragraph) descriptions.push(paragraph);
      } else if (block.type === 'shortcut') {
        var shortcut = shortcutFor(workspace, data.shortcut_name);
        if (shortcut) {
          var shortcutKey = (shortcut.link_type || shortcut.type || '') + '|' + (shortcut.link_to || shortcut.label || '');
          if (!seenShortcuts[shortcutKey]) {
            seenShortcuts[shortcutKey] = true;
            shortcuts.push(shortcut);
          }
        }
      } else if (block.type === 'card') {
        for (var i = 0; i < groups.length; i++) {
          if (eq(groups[i].label, data.card_name) || eq(groups[i].name, data.card_name)) {
            if (!seenCards[groups[i].label]) {
              seenCards[groups[i].label] = true;
              cards.push(groups[i]);
            }
            break;
          }
        }
      }
    });

    if (!header) header = workspace.title || workspace.label || workspace.name;

    if (!shortcuts.length) {
      var source = (workspace.shortcuts && workspace.shortcuts.length)
        ? workspace.shortcuts
        : (workspace.links || []).filter(function (link) {
            var type = linkType(link);
            return (link.type || '') !== 'Card Break' && (type === 'DocType' || type === 'Page');
          });
      source.slice(0, 16).forEach(function (shortcut) {
        var key = (shortcut.link_type || shortcut.type || '') + '|' + (shortcut.link_to || shortcut.label || '');
        if (!seenShortcuts[key]) {
          seenShortcuts[key] = true;
          shortcuts.push(shortcut);
        }
      });
    }

    groups.forEach(function (group) {
      if (!seenCards[group.label]) {
        seenCards[group.label] = true;
        cards.push(group);
      }
    });

    return {
      header: header,
      description: descriptions.join(' '),
      shortcuts: shortcuts,
      cards: cards
    };
  }

  function shortcutHtml(shortcut) {
    var label = shortcut.label || shortcut.link_to || 'Open';
    var href = linkTarget(shortcut);
    if (!href) return '';
    return '<a class="shortcut" ' + linkHrefAttr(shortcut) + ' data-link="1">' +
      '<span class="shortcut-icon">' + esc(firstLetter(label)) + '</span>' +
      '<span class="shortcut-label">' + esc(label) + '</span>' +
      '<span class="shortcut-open">Open</span>' +
    '</a>';
  }

  function cardLinkRow(link, label, countDoctype) {
    var href = linkTarget(link);
    if (!href) return '';
    var countHtml = countDoctype
      ? '<span class="count" data-count-doctype="' + esc(countDoctype) + '">…</span> '
      : '';
    return '<a class="card-row" ' + linkHrefAttr(link) + ' data-link="1">' +
      '<span class="row-label">' + esc(label) + '</span>' +
      '<span class="row-right">' + countHtml + '<span class="pill">Open</span></span>' +
    '</a>';
  }

  function cardHtml(group) {
    var links = group.links.filter(function (link) {
      return !!linkTarget(link);
    });

    var rows = '';
    if (links.length === 1 && linkType(links[0]) === 'DocType') {
      rows = cardLinkRow(links[0], 'Records', links[0].link_to);
    } else {
      links.forEach(function (link) {
        rows += cardLinkRow(link, link.label || link.link_to, null);
      });
    }
    if (!rows) {
      rows = '<div class="card-row"><span class="row-label">No links</span>' +
        '<span class="row-right"><span class="pill muted">Empty</span></span></div>';
    }

    return '<article class="card">' +
      '<div class="card-head">' +
        '<h3>' + esc(group.label || 'Section') + '</h3>' +
        '<p>Open this section.</p>' +
      '</div>' +
      '<div class="card-rows">' + rows + '</div>' +
    '</article>';
  }

  function hydrateCounts(root) {
    var elements = root.querySelectorAll('[data-count-doctype]');
    Array.prototype.forEach.call(elements, function (el) {
      var doctype = el.getAttribute('data-count-doctype');
      if (!doctype) return;
      // `reportview.get_count` currently returns 0 for GET/POST on this
      // runtime, so use the same list endpoint the table view uses. Cap the
      // fetch and show 200+ when the page is saturated.
      apiGet('/api/resource/' + encodeURIComponent(doctype) + '?limit=200')
        .then(function (response) {
          var rows = response.data || [];
          el.textContent = rows.length >= 200 ? '200+' : String(rows.length);
        })
        .catch(function () {
          el.textContent = '—';
        });
    });
  }

  function renderWorkspace(workspace) {
    if (!workspace) {
      renderSidebar(null, null);
      setContext('Workspace');
      mainEl.innerHTML = '<div class="empty">No workspaces are available for this account.</div>';
      return;
    }

    renderSidebar(workspace, null);
    var model = buildWorkspaceModel(workspace);

    var html = '<h1 class="page-title">' + esc(model.header) + '</h1>';
    if (model.description) {
      html += '<p class="page-sub">' + esc(model.description) + '</p>';
    }

    if (model.shortcuts.length) {
      html += '<div class="section-label">Shortcuts</div><div class="shortcut-grid">';
      model.shortcuts.forEach(function (shortcut) {
        html += shortcutHtml(shortcut);
      });
      html += '</div>';
    }

    if (model.cards.length) {
      html += '<div class="section-label">Cards</div><div class="card-grid">';
      model.cards.forEach(function (group) {
        html += cardHtml(group);
      });
      html += '</div>';
    }

    mainEl.innerHTML = html;
    setContext(workspace.label || workspace.title || workspace.name);
    hydrateCounts(mainEl);
  }

  /* ----------------------------------------------------------- list view */

  function fetchMeta(doctype) {
    var key = String(doctype || '').toLowerCase();
    if (metaCache[key]) return Promise.resolve(metaCache[key]);

    return apiGet('/api/method/frappe.desk.form.load.getdoctype?doctype=' + encodeURIComponent(doctype))
      .then(function (response) {
        var docs = response.docs || [];
        var meta = null;
        for (var i = 0; i < docs.length; i++) {
          if (eq(docs[i].name, doctype)) {
            meta = docs[i];
            break;
          }
        }
        if (!meta) meta = docs[0] || { name: doctype, fields: [] };

        var result = { meta: meta, children: {} };
        docs.forEach(function (doc) {
          if (doc && doc.name) result.children[doc.name] = doc;
        });
        metaCache[key] = result;
        return result;
      });
  }

  function loadRows(doctype) {
    var base = '/api/resource/' + encodeURIComponent(doctype) + '?limit=200';
    return apiGet(base + '&order_by=' + encodeURIComponent('modified desc'))
      .catch(function () {
        return apiGet(base);
      })
      .then(function (response) {
        return response.data || [];
      });
  }

  function columnLabel(field) {
    return field.label || field.fieldname || '';
  }

  function buildListColumns(meta, rows) {
    var keys = {};
    if (rows.length) {
      Object.keys(rows[0]).forEach(function (key) {
        keys[key] = true;
      });
    }

    var fields = ((meta && meta.fields) || []).filter(function (field) {
      return field.fieldname &&
        !field.hidden &&
        !LAYOUT_TYPES[field.fieldtype] &&
        field.fieldtype !== 'Button';
    });

    var available = fields.filter(function (field) {
      return !rows.length || keys[field.fieldname];
    });
    var inList = available.filter(function (field) {
      return field.in_list_view;
    });
    var columns = (inList.length ? inList : available).slice(0, 6);

    if (!columns.length && rows.length) {
      Object.keys(rows[0]).forEach(function (key) {
        if (['fields', 'doctype', 'parent', 'parentfield', 'parenttype', 'idx'].indexOf(key) !== -1) return;
        if (columns.length >= 6) return;
        columns.push({ fieldname: key, label: key });
      });
    }

    var hasName = columns.some(function (column) {
      return column.fieldname === 'name';
    });
    if (!hasName) {
      columns.unshift({ fieldname: 'name', label: 'Name' });
    }

    return columns;
  }

  function formatCell(row, column) {
    var value = row[column.fieldname];
    if (value == null || value === '') return '';
    var type = column.fieldtype;
    if (type === 'Check') return Number(value) ? 'Yes' : 'No';
    if (type === 'Date' || type === 'Datetime') return String(value).replace('T', ' ').slice(0, type === 'Date' ? 10 : 16);
    if (Array.isArray(value)) return value.length + ' row' + (value.length === 1 ? '' : 's');
    if (typeof value === 'object') return '{…}';
    return String(value);
  }

  function renderList(doctype) {
    var owner = workspaceForDoctype(doctype);
    renderSidebar(owner, doctype);
    setContext(doctype);
    mainEl.innerHTML =
      '<div class="page-head">' +
        '<div>' +
          '<h1 class="page-title">' + esc(doctype) + '</h1>' +
          '<p class="page-sub" id="list-sub">Loading records…</p>' +
        '</div>' +
        '<div class="page-actions" id="list-actions"></div>' +
      '</div>' +
      '<div id="list-body"><div class="loading"><span class="spinner"></span>Loading ' + esc(doctype) + '…</div></div>';

    if (!canManageForms) {
      var notice = document.createElement('div');
      notice.className = 'notice';
      notice.textContent = 'Read-only list. Document forms require the System Manager or SQL Executor role.';
      mainEl.querySelector('.page-head').insertAdjacentElement('afterend', notice);
    }

    Promise.all([fetchMeta(doctype).catch(function () { return { meta: { name: doctype, fields: [] }, children: {} }; }), loadRows(doctype)])
      .then(function (results) {
        var meta = results[0].meta;
        var rows = results[1];
        currentRows = rows;
        currentColumns = buildListColumns(meta, rows);

        var actions = document.getElementById('list-actions');
        if (actions && canManageForms) {
          actions.innerHTML = '<button type="button" class="btn" id="new-record">New</button>';
          document.getElementById('new-record').addEventListener('click', function () {
            go('/desk/' + slug(doctype) + '/new');
          });
        }

        var subtitle = document.getElementById('list-sub');
        if (subtitle) {
          subtitle.textContent = rows.length + ' record' + (rows.length === 1 ? '' : 's');
        }

        renderListTable(doctype, rows);
      })
      .catch(function (error) {
        var classic = '/desk-classic' + window.location.pathname.replace(/^\/desk/, '');
        document.getElementById('list-body').innerHTML =
          '<div class="empty">Could not load ' + esc(doctype) + ': ' + esc(error.message) +
          '<br><br><a class="btn ghost" href="' + esc(classic) + '">Open in classic desk</a></div>';
      });
  }

  function renderListTable(doctype, rows) {
    var body = document.getElementById('list-body');
    if (!body) return;

    if (!rows.length) {
      body.innerHTML = '<div class="table-panel"><div class="empty">No ' + esc(doctype) + ' records found.</div></div>';
      return;
    }

    var headerCells = currentColumns.map(function (column) {
      return '<th>' + esc(columnLabel(column)) + '</th>';
    }).join('');

    body.innerHTML =
      '<div class="table-panel">' +
        '<div class="table-toolbar">' +
          '<span class="meta" id="list-count">' + rows.length + ' loaded</span>' +
          '<input class="table-search" id="list-filter" type="text" placeholder="Filter records" autocomplete="off">' +
        '</div>' +
        '<div class="table-wrap">' +
          '<table class="data">' +
            '<thead><tr>' + headerCells + '</tr></thead>' +
            '<tbody id="list-rows"></tbody>' +
          '</table>' +
        '</div>' +
      '</div>';

    fillListRows(doctype, rows);

    var filter = document.getElementById('list-filter');
    if (filter) {
      filter.addEventListener('input', function () {
        var query = filter.value.trim().toLowerCase();
        var filtered = !query ? rows : rows.filter(function (row) {
          return currentColumns.some(function (column) {
            return formatCell(row, column).toLowerCase().indexOf(query) !== -1;
          });
        });
        fillListRows(doctype, filtered);
        var count = document.getElementById('list-count');
        if (count) count.textContent = filtered.length + ' shown';
      });
    }
  }

  function fillListRows(doctype, rows) {
    var tbody = document.getElementById('list-rows');
    if (!tbody) return;
    tbody.innerHTML = rows.map(function (row, index) {
      var cells = currentColumns.map(function (column) {
        var value = formatCell(row, column);
        var cls = column.fieldname === 'name' ? ' class="name-cell"' : '';
        return '<td' + cls + ' title="' + esc(value) + '">' + esc(value) + '</td>';
      }).join('');
      return '<tr data-row="' + index + '"' + (canManageForms ? ' class="clickable"' : '') + '>' + cells + '</tr>';
    }).join('');

    if (!canManageForms) return;
    Array.prototype.forEach.call(tbody.querySelectorAll('tr'), function (rowEl) {
      rowEl.addEventListener('click', function () {
        var row = rows[Number(rowEl.getAttribute('data-row'))];
        if (!row) return;
        go('/desk/' + slug(doctype) + '/' + encodeURIComponent(row.name));
      });
    });
  }

  /* ----------------------------------------------------------- form view */

  function fieldValue(doc, field) {
    var value = doc ? doc[field.fieldname] : undefined;
    if (value == null || value === '') {
      value = field.default != null ? field.default : '';
    }
    return value;
  }

  function isReadOnly(field) {
    return field.fieldname === 'name' || field.read_only || field.fieldtype === 'Read Only';
  }

  function inputHtml(field, value, existing) {
    var name = esc(field.fieldname);
    var type = field.fieldtype;
    var readOnly = isReadOnly(field) ? ' readonly' : '';
    var required = field.req ? ' <span class="req">*</span>' : '';
    var label = '<label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>';

    if (type === 'Check') {
      var checked = Number(value) === 1 || value === true || value === '1';
      return '<div class="field"><label>&nbsp;</label><label class="check-field">' +
        '<input id="f-' + name + '" type="checkbox" data-field="' + name + '" ' + (checked ? 'checked' : '') + readOnly + '> ' +
        esc(field.label || field.fieldname) +
      '</label></div>';
    }

    if (type === 'Select') {
      var options = String(field.options || '').split('\n').filter(function (option) {
        return option !== '';
      });
      var optionHtml = '<option value=""></option>' + options.map(function (option) {
        var selected = String(value) === option ? ' selected' : '';
        return '<option value="' + esc(option) + '"' + selected + '>' + esc(option) + '</option>';
      }).join('');
      return '<div class="field"><label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>' +
        '<select id="f-' + name + '" data-field="' + name + '"' + readOnly + '>' + optionHtml + '</select></div>';
    }

    if (type === 'Text' || type === 'Small Text' || type === 'Long Text' || type === 'Text Editor' || type === 'Code' || type === 'JSON' || type === 'Markdown') {
      return '<div class="field full"><label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>' +
        '<textarea id="f-' + name + '" data-field="' + name + '" rows="' + (type === 'Small Text' ? 3 : 6) + '"' + readOnly + '>' + esc(value) + '</textarea></div>';
    }

    if (type === 'Int' || type === 'Float' || type === 'Currency' || type === 'Percent' || type === 'Rating') {
      return '<div class="field"><label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>' +
        '<input id="f-' + name + '" type="number" step="' + (type === 'Int' ? '1' : 'any') + '" data-field="' + name + '" value="' + esc(value) + '"' + readOnly + '></div>';
    }

    if (type === 'Date') {
      var dateValue = String(value || '').slice(0, 10);
      return '<div class="field"><label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>' +
        '<input id="f-' + name + '" type="date" data-field="' + name + '" value="' + esc(dateValue) + '"' + readOnly + '></div>';
    }

    if (type === 'Datetime') {
      var dt = String(value || '').replace(' ', 'T').slice(0, 16);
      return '<div class="field"><label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>' +
        '<input id="f-' + name + '" type="datetime-local" data-field="' + name + '" value="' + esc(dt) + '"' + readOnly + '></div>';
    }

    if (type === 'Time') {
      return '<div class="field"><label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>' +
        '<input id="f-' + name + '" type="time" data-field="' + name + '" value="' + esc(String(value || '').slice(0, 5)) + '"' + readOnly + '></div>';
    }

    if (type === 'Password') {
      var placeholder = existing ? ' placeholder="Leave blank to keep current"' : '';
      return '<div class="field"><label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>' +
        '<input id="f-' + name + '" type="password" autocomplete="new-password" data-field="' + name + '" value=""' + placeholder + readOnly + '></div>';
    }

    if (type === 'Table' || type === 'Table MultiSelect') {
      return '<div class="field full"><label>' + esc(field.label || field.fieldname) + '</label>' +
        '<div data-child-table="' + name + '"></div></div>';
    }

    return '<div class="field"><label for="f-' + name + '">' + esc(field.label || field.fieldname) + required + '</label>' +
      '<input id="f-' + name + '" type="text" data-field="' + name + '" value="' + esc(value) + '"' + readOnly + '></div>';
  }

  function renderFormPanels(meta, doc, existing) {
    var fields = ((meta && meta.fields) || []).filter(function (field) {
      return field.fieldname &&
        !field.hidden &&
        !LAYOUT_TYPES[field.fieldtype] &&
        field.fieldtype !== 'Button' &&
        field.fieldtype !== 'HTML';
    });

    var panels = [];
    var current = { label: '', fields: [] };
    panels.push(current);

    fields.forEach(function (field) {
      if (field.fieldtype === 'Tab Break' || field.fieldtype === 'Section Break') {
        current = { label: field.label || '', fields: [] };
        panels.push(current);
        return;
      }
      if (LAYOUT_TYPES[field.fieldtype]) return;
      current.fields.push(field);
    });

    return panels.filter(function (panel) {
      return panel.fields.length || panel.label;
    }).map(function (panel) {
      var html = '<section class="form-panel">';
      if (panel.label) html += '<h3>' + esc(panel.label) + '</h3>';
      html += '<div class="form-grid">';
      panel.fields.forEach(function (field) {
        html += inputHtml(field, fieldValue(doc, field), existing);
      });
      html += '</div></section>';
      return html;
    }).join('');
  }

  function childColumns(meta) {
    var fields = ((meta && meta.fields) || []).filter(function (field) {
      return field.fieldname &&
        !field.hidden &&
        !LAYOUT_TYPES[field.fieldtype] &&
        field.fieldtype !== 'Button' &&
        field.fieldtype !== 'HTML';
    });
    var inList = fields.filter(function (field) {
      return field.in_list_view;
    });
    return (inList.length ? inList : fields).slice(0, 6);
  }

  function syncChildRows(fieldname) {
    var container = mainEl.querySelector('[data-child-table="' + fieldname + '"]');
    if (!container) return;
    var rows = childRows[fieldname] || [];
    Array.prototype.forEach.call(container.querySelectorAll('[data-child-field]'), function (input) {
      var index = Number(input.getAttribute('data-row-index'));
      var field = input.getAttribute('data-child-field');
      if (!rows[index]) return;
      if (input.type === 'checkbox') rows[index][field] = input.checked ? 1 : 0;
      else if (input.type === 'number') rows[index][field] = input.value === '' ? 0 : Number(input.value);
      else rows[index][field] = input.value;
    });
  }

  function renderChildTable(fieldname) {
    var container = mainEl.querySelector('[data-child-table="' + fieldname + '"]');
    if (!container) return;
    var meta = childMetas[fieldname];
    var rows = childRows[fieldname] || [];
    if (!meta) {
      container.innerHTML = '<div class="empty">Child table metadata is not available.</div>';
      return;
    }
    var columns = childColumns(meta);
    if (!columns.length) {
      container.innerHTML = '<div class="empty">This child table has no editable fields.</div>';
      return;
    }

    var header = columns.map(function (column) {
      return '<th>' + esc(columnLabel(column)) + '</th>';
    }).join('') + '<th style="width:36px"></th>';

    var body = rows.map(function (row, rowIndex) {
      var cells = columns.map(function (column) {
        var value = row[column.fieldname] == null ? '' : row[column.fieldname];
        var cell;
        if (column.fieldtype === 'Check') {
          cell = '<input type="checkbox" data-row-index="' + rowIndex + '" data-child-field="' + esc(column.fieldname) + '" ' +
            (Number(value) === 1 ? 'checked' : '') + '>';
        } else if (column.fieldtype === 'Select') {
          var options = String(column.options || '').split('\n').filter(Boolean);
          cell = '<select data-row-index="' + rowIndex + '" data-child-field="' + esc(column.fieldname) + '">' +
            '<option value=""></option>' +
            options.map(function (option) {
              return '<option value="' + esc(option) + '"' + (String(value) === option ? ' selected' : '') + '>' + esc(option) + '</option>';
            }).join('') +
          '</select>';
        } else {
          cell = '<input type="text" data-row-index="' + rowIndex + '" data-child-field="' + esc(column.fieldname) + '" value="' + esc(value) + '">';
        }
        return '<td>' + cell + '</td>';
      }).join('');
      return '<tr>' + cells + '<td><button type="button" class="icon-btn" data-del-row="' + rowIndex + '" title="Remove row">×</button></td></tr>';
    }).join('');

    container.innerHTML =
      '<table class="child-table"><thead><tr>' + header + '</tr></thead><tbody>' + body + '</tbody></table>' +
      '<div class="child-actions"><span></span><button type="button" class="btn ghost" data-add-row="' + esc(fieldname) + '">Add row</button></div>';

    if (container.getAttribute('data-bound') === '1') return;
    container.setAttribute('data-bound', '1');
    container.addEventListener('click', function (event) {
      var add = event.target.closest('[data-add-row]');
      if (add) {
        syncChildRows(fieldname);
        var blank = {};
        ((meta.fields || [])).forEach(function (field) {
          if (field.default != null) blank[field.fieldname] = field.default;
        });
        childRows[fieldname].push(blank);
        renderChildTable(fieldname);
        return;
      }
      var del = event.target.closest('[data-del-row]');
      if (del) {
        syncChildRows(fieldname);
        childRows[fieldname].splice(Number(del.getAttribute('data-del-row')), 1);
        renderChildTable(fieldname);
      }
    });
  }

  function renderForm(doctype, name) {
    if (!canManageForms) {
      go('/desk/' + slug(doctype));
      return;
    }

    var isNew = !name || name === 'new';
    var owner = workspaceForDoctype(doctype);
    renderSidebar(owner, doctype);
    setContext(isNew ? 'New ' + doctype : name);

    mainEl.innerHTML = '<div class="loading"><span class="spinner"></span>Loading form…</div>';

    var docPromise = isNew
      ? Promise.resolve({})
      : apiGet('/api/resource/' + encodeURIComponent(doctype) + '/' + encodeURIComponent(name))
          .then(function (response) { return response.data || {}; });

    Promise.all([fetchMeta(doctype), docPromise])
      .then(function (results) {
        var meta = results[0].meta;
        var children = results[0].children;
        var doc = results[1];
        var existing = !isNew;
        var title = existing ? (doc.name || name) : 'New ' + doctype;

        childRows = {};
        childMetas = {};
        ((meta.fields) || []).forEach(function (field) {
          if (field.fieldtype === 'Table' || field.fieldtype === 'Table MultiSelect') {
            var childMeta = children[field.options] || { name: field.options, fields: [] };
            childMetas[field.fieldname] = childMeta;
            childRows[field.fieldname] = Array.isArray(doc[field.fieldname])
              ? doc[field.fieldname].map(function (row) { return Object.assign({}, row); })
              : [];
          }
        });

        var panels = renderFormPanels(meta, doc, existing);

        mainEl.innerHTML =
          '<div class="page-head">' +
            '<div>' +
              '<h1 class="page-title">' + esc(title) + '</h1>' +
              '<p class="page-sub">' + esc(doctype) + '</p>' +
            '</div>' +
            '<div class="page-actions">' +
              '<button type="button" class="btn ghost" id="form-back">Back</button>' +
              (existing ? '<button type="button" class="btn danger" id="form-delete">Delete</button>' : '') +
              '<button type="button" class="btn" id="form-save">Save</button>' +
            '</div>' +
          '</div>' +
          '<form id="doc-form" autocomplete="off">' + panels + '</form>';

        Object.keys(childRows).forEach(function (fieldname) {
          renderChildTable(fieldname);
        });

        document.getElementById('form-back').addEventListener('click', function () {
          go('/desk/' + slug(doctype));
        });

        if (existing) {
          document.getElementById('form-delete').addEventListener('click', function () {
            if (!window.confirm('Delete ' + doctype + ' "' + title + '"?')) return;
            apiDelete('/api/resource/' + encodeURIComponent(doctype) + '/' + encodeURIComponent(name))
              .then(function () {
                toast('Deleted');
                go('/desk/' + slug(doctype));
              })
              .catch(function (error) { toast(error.message, 'error'); });
          });
        }

        document.getElementById('form-save').addEventListener('click', function () {
          saveForm(doctype, name, meta, existing);
        });

        var formEl = document.getElementById('doc-form');
        if (formEl) {
          formEl.addEventListener('submit', function (event) {
            event.preventDefault();
            saveForm(doctype, name, meta, existing);
          });
        }
      })
      .catch(function (error) {
        var classic = '/desk-classic' + window.location.pathname.replace(/^\/desk/, '');
        mainEl.innerHTML = '<div class="empty">Could not load the form: ' + esc(error.message) +
          '<br><br><a class="btn ghost" href="' + esc(classic) + '">Open in classic desk</a></div>';
      });
  }

  function saveForm(doctype, name, meta, existing) {
    var fieldMap = {};
    ((meta && meta.fields) || []).forEach(function (field) {
      fieldMap[field.fieldname] = field;
    });

    var payload = {};
    Array.prototype.forEach.call(mainEl.querySelectorAll('[data-field]'), function (input) {
      var fieldname = input.getAttribute('data-field');
      var field = fieldMap[fieldname];
      if (!field || isReadOnly(field)) return;

      if (input.type === 'checkbox') {
        payload[fieldname] = input.checked ? 1 : 0;
        return;
      }
      if (field.fieldtype === 'Password') {
        if (input.value !== '') payload[fieldname] = input.value;
        return;
      }
      if (input.type === 'number') {
        payload[fieldname] = input.value === '' ? 0 : Number(input.value);
        return;
      }
      if (field.fieldtype === 'Datetime') {
        if (input.value) {
          var dt = input.value.replace('T', ' ');
          if (dt.length === 16) dt += ':00';
          payload[fieldname] = dt;
        } else {
          payload[fieldname] = null;
        }
        return;
      }
      payload[fieldname] = input.value;
    });

    Object.keys(childRows).forEach(function (fieldname) {
      syncChildRows(fieldname);
      payload[fieldname] = childRows[fieldname];
    });

    var saveButton = document.getElementById('form-save');
    if (saveButton) {
      saveButton.disabled = true;
      saveButton.textContent = 'Saving…';
    }

    var requestPromise = existing
      ? apiPut('/api/resource/' + encodeURIComponent(doctype) + '/' + encodeURIComponent(name), payload)
      : apiPost('/api/resource/' + encodeURIComponent(doctype), payload);

    requestPromise
      .then(function (response) {
        toast(existing ? 'Saved' : 'Created');
        var savedName = (response.data && response.data.name) || name;
        if (existing) {
          render();
        } else {
          go('/desk/' + slug(doctype) + '/' + encodeURIComponent(savedName));
        }
      })
      .catch(function (error) {
        toast(error.message, 'error');
        if (saveButton) {
          saveButton.disabled = false;
          saveButton.textContent = 'Save';
        }
      });
  }

  /* ------------------------------------------------------------- router */

  function render() {
    var route = resolveRoute();
    if (!route) return;

    if (route.type === 'workspace') {
      renderWorkspace(route.workspace);
      return;
    }

    if (route.type === 'list') {
      renderList(route.doctype);
      return;
    }

    if (route.type === 'form') {
      renderForm(route.doctype, route.name);
      return;
    }

    renderWorkspace(defaultWorkspace());
  }

  function bootDesk() {
    buildDocRoutes();
    buildSearchIndex();
    buildShell();
    render();

    window.addEventListener('popstate', render);

    document.addEventListener('click', function (event) {
      var link = event.target.closest('a[href^="/desk/"]');
      if (!link) return;
      if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      if (link.getAttribute('data-full') === '1') return;
      event.preventDefault();
      go(link.getAttribute('href'));
    });
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', bootDesk);
  } else {
    bootDesk();
  }
})();
