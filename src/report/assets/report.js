'use strict';

(() => {
  const report = JSON.parse(document.getElementById('testsweeper-data').textContent);
  const tabs = [...document.querySelectorAll('[role="tab"]')];
  const panels = [...document.querySelectorAll('[role="tabpanel"]')];

  function activateTab(tab, moveFocus = false) {
    for (const candidate of tabs) {
      const selected = candidate === tab;
      candidate.setAttribute('aria-selected', String(selected));
      candidate.tabIndex = selected ? 0 : -1;
    }
    for (const panel of panels) {
      panel.hidden = panel.dataset.view !== tab.dataset.view;
    }
    if (moveFocus) tab.focus();
  }

  for (const [index, tab] of tabs.entries()) {
    tab.addEventListener('click', () => activateTab(tab));
    tab.addEventListener('keydown', (event) => {
      let target;
      if (event.key === 'ArrowDown' || event.key === 'ArrowRight') {
        target = tabs[(index + 1) % tabs.length];
      } else if (event.key === 'ArrowUp' || event.key === 'ArrowLeft') {
        target = tabs[(index - 1 + tabs.length) % tabs.length];
      } else if (event.key === 'Home') {
        target = tabs[0];
      } else if (event.key === 'End') {
        target = tabs[tabs.length - 1];
      }
      if (target) {
        event.preventDefault();
        activateTab(target, true);
      }
    });
  }

  const text = (tag, value, className) => {
    const element = document.createElement(tag);
    element.textContent = String(value);
    if (className) element.className = className;
    return element;
  };

  function formatDuration(milliseconds) {
    if (milliseconds === null || milliseconds === undefined) return '—';
    if (milliseconds >= 1000) return `${(milliseconds / 1000).toFixed(2)} s`;
    return `${milliseconds} ms`;
  }

  function formatPercent(value) {
    return `${Number(value).toFixed(2)}%`;
  }

  function renderDiagnostics(target, diagnostics) {
    target.replaceChildren();
    if (!diagnostics.length) {
      target.append(text('p', 'No campaign diagnostics.', 'empty-state'));
      return;
    }
    for (const diagnostic of diagnostics) {
      const item = document.createElement('div');
      item.className = 'diagnostic';
      const heading = document.createElement('p');
      const code = text('code', diagnostic.code);
      heading.append(code, document.createTextNode(` · ${diagnostic.phase}`));
      const summary = text(
        'p',
        `${diagnostic.summary}${diagnostic.truncated ? ' (truncated)' : ''}`,
      );
      item.append(heading, summary);
      target.append(item);
    }
  }

  function renderOverview(overview, pareto, diagnostics) {
    const health = document.getElementById('campaign-health');
    health.textContent = overview.exact_verified
      ? 'Complete · Exact verified'
      : `${report.status.replace('_', ' ')} · Exact unverified`;
    health.classList.toggle('incomplete', !overview.exact_verified);

    const savedPercent = overview.full_work_ms === 0
      ? 0
      : Math.max(0, (1 - overview.exact_work_ms / overview.full_work_ms) * 100);
    const metrics = [
      ['Observed tests', overview.total_tests, `${overview.passing_tests} passed`],
      ['Exact portfolio', overview.exact_tests, overview.exact_verified ? 'freshly verified' : 'not certified'],
      ['Estimated work', formatDuration(overview.exact_work_ms), `${savedPercent.toFixed(1)}% below full summed work`],
      ['Signal elements', overview.signal_elements, `${overview.diagnostic_count} diagnostics`],
    ];
    if (report.mutation_summary) {
      const summary = report.mutation_summary;
      metrics.push([
        'Mutants tested',
        summary.tested,
        `${summary.generated} generated · ${summary.dropped_by_budget} dropped by budget`,
      ]);
    }
    const grid = document.getElementById('overview-metrics');
    grid.replaceChildren();
    for (const [label, value, note] of metrics) {
      const metric = document.createElement('dl');
      metric.className = 'metric';
      metric.append(text('dt', label), text('dd', value), text('small', note));
      grid.append(metric);
    }
    renderPareto(document.getElementById('overview-pareto'), pareto);
    renderDiagnostics(document.getElementById('overview-diagnostics'), diagnostics);
  }

  function svgElement(name, attributes = {}) {
    const element = document.createElementNS('http://www.w3.org/2000/svg', name);
    for (const [key, value] of Object.entries(attributes)) {
      element.setAttribute(key, String(value));
    }
    return element;
  }

  function renderPareto(target, points) {
    target.replaceChildren();
    if (!points.length) {
      target.append(text('p', 'No Pareto frontier is available.', 'empty-state'));
      return;
    }
    const width = 720;
    const height = 320;
    const margin = { top: 32, right: 125, bottom: 48, left: 70 };
    const chartWidth = width - margin.left - margin.right;
    const chartHeight = height - margin.top - margin.bottom;
    const maximumWork = Math.max(...points.map((point) => point.estimated_work_ms), 1);
    const minimumCoverage = Math.max(0, Math.min(...points.map((point) => point.coverage_percent)) - 2);
    const coverageRange = Math.max(100 - minimumCoverage, 1);
    const x = (point) => margin.left + point.estimated_work_ms / maximumWork * chartWidth;
    const y = (point) => margin.top + (100 - point.coverage_percent) / coverageRange * chartHeight;

    const svg = svgElement('svg', {
      class: 'pareto-chart',
      viewBox: `0 0 ${width} ${height}`,
      role: 'img',
      'aria-labelledby': 'pareto-title pareto-description',
    });
    const title = svgElement('title', { id: 'pareto-title' });
    title.textContent = 'Pareto frontier of coverage and estimated work';
    const description = svgElement('desc', { id: 'pareto-description' });
    description.textContent = 'Each directly labeled point shows selected tests and minimum signal-family coverage.';
    svg.append(title, description);

    for (let index = 0; index <= 4; index += 1) {
      const gridY = margin.top + chartHeight * index / 4;
      svg.append(svgElement('line', {
        x1: margin.left,
        x2: margin.left + chartWidth,
        y1: gridY,
        y2: gridY,
        class: 'chart-grid',
      }));
    }
    const path = points
      .map((point, index) => `${index === 0 ? 'M' : 'L'} ${x(point)} ${y(point)}`)
      .join(' ');
    svg.append(svgElement('path', { d: path, class: 'chart-line' }));

    for (const point of points) {
      const pointX = x(point);
      const pointY = y(point);
      svg.append(svgElement('circle', {
        cx: pointX,
        cy: pointY,
        r: 5,
        class: 'chart-point',
      }));
      const label = svgElement('text', {
        x: Math.min(pointX + 10, width - margin.right + 12),
        y: Math.max(pointY - 9, 14),
        class: 'chart-label',
      });
      label.textContent = `${point.selected_count} tests · ${point.coverage_percent.toFixed(1)}%`;
      svg.append(label);
    }
    const xAxis = svgElement('text', {
      x: margin.left + chartWidth / 2,
      y: height - 10,
      class: 'chart-axis',
      'text-anchor': 'middle',
    });
    xAxis.textContent = 'Estimated summed work →';
    const yAxis = svgElement('text', {
      x: 16,
      y: margin.top + chartHeight / 2,
      class: 'chart-axis',
      transform: `rotate(-90 16 ${margin.top + chartHeight / 2})`,
      'text-anchor': 'middle',
    });
    yAxis.textContent = 'Minimum coverage →';
    svg.append(xAxis, yAxis);
    target.append(svg);
  }

  function renderPortfolios(portfolios) {
    const picker = document.getElementById('portfolio-picker');
    const detail = document.getElementById('portfolio-detail');
    picker.replaceChildren();
    if (!portfolios.length) {
      detail.replaceChildren(text('p', 'No portfolios are available.', 'empty-state'));
      return;
    }

    const buttons = [];
    const select = (portfolio, selectedButton) => {
      for (const button of buttons) {
        button.setAttribute('aria-pressed', String(button === selectedButton));
      }
      detail.replaceChildren();
      const heading = text('h3', `${portfolio.label} portfolio`);
      const summary = text(
        'p',
        `${portfolio.selected_count} tests · ${formatDuration(portfolio.estimated_work_ms)} estimated summed work`,
      );
      const manifest = document.createElement('p');
      manifest.append(document.createTextNode('Manifest: '), text('code', portfolio.manifest));
      const bars = document.createElement('div');
      bars.className = 'coverage-bars';
      for (const family of portfolio.coverage) {
        const row = document.createElement('div');
        row.className = 'coverage-bar';
        const track = document.createElement('div');
        track.className = 'bar-track';
        const fill = document.createElement('div');
        fill.className = 'bar-fill';
        fill.style.width = `${Math.min(family.percent, 100)}%`;
        track.append(fill);
        row.append(text('span', family.family), track, text('strong', formatPercent(family.percent)));
        bars.append(row);
      }
      const listHeading = text('h3', 'Selected tests');
      const list = document.createElement('ol');
      list.className = 'selected-list';
      for (const selected of portfolio.selected) list.append(text('li', selected));
      detail.append(heading, summary, manifest, bars, listHeading, list);
    };

    for (const [index, portfolio] of portfolios.entries()) {
      const button = document.createElement('button');
      button.type = 'button';
      button.setAttribute('aria-pressed', String(index === 0));
      button.append(
        text('strong', portfolio.label),
        text('span', `${portfolio.selected_count} tests · ${formatDuration(portfolio.estimated_work_ms)}`),
      );
      button.addEventListener('click', () => select(portfolio, button));
      buttons.push(button);
      picker.append(button);
    }
    select(portfolios[0], buttons[0]);
  }

  function renderTests(tests) {
    const rowsTarget = document.getElementById('test-rows');
    const filter = document.getElementById('test-filter');
    const count = document.getElementById('test-count');
    const detail = document.getElementById('test-detail');
    const indexed = tests.map((test, index) => ({ test, index }));
    let sortKey = null;
    let sortDirection = 1;

    const showDetail = (test) => {
      detail.replaceChildren();
      detail.append(text('h3', test.name));
      const identity = document.createElement('p');
      identity.append(text('code', test.id));
      detail.append(identity);
      detail.append(text('p', `Outcome: ${test.outcome} · ordinary ${formatDuration(test.duration_ms)} · instrumented ${formatDuration(test.instrumented_duration_ms)}`));
      detail.append(text('p', `Unique contribution: ${test.unique_contribution} elements`));
      detail.append(text('p', `Stability: ${test.stability}`));
      if (test.mutation_quality !== null && test.mutation_quality !== undefined) {
        detail.append(text('p', `Mutation quality: ${formatPercent(test.mutation_quality)}`));
      }
      if (test.dominated_by) detail.append(text('p', `Dominated by: ${test.dominated_by}`));
      detail.append(text('h3', 'Portfolio membership'));
      detail.append(text('p', test.memberships.join(', ') || 'Not selected'));
      detail.append(text('h3', 'Evidence'));
      if (test.evidence.length) {
        const list = document.createElement('ul');
        for (const item of test.evidence) list.append(text('li', item));
        detail.append(list);
      } else {
        detail.append(text('p', 'No selection evidence recorded.', 'empty-state'));
      }
    };

    const render = () => {
      const query = filter.value.trim().toLocaleLowerCase();
      let visible = indexed.filter(({ test }) => [
        test.name,
        test.package,
        test.target,
        test.outcome,
        ...test.memberships,
      ].join(' ').toLocaleLowerCase().includes(query));
      if (sortKey) {
        visible = visible.slice().sort((left, right) => {
          const a = left.test[sortKey];
          const b = right.test[sortKey];
          const comparison = typeof a === 'number'
            ? a - b
            : String(a).localeCompare(String(b), undefined, { numeric: true, sensitivity: 'base' });
          return comparison === 0 ? left.index - right.index : comparison * sortDirection;
        });
      }
      rowsTarget.replaceChildren();
      for (const { test } of visible) {
        const row = document.createElement('tr');
        row.dataset.testRow = '';
        row.tabIndex = 0;
        row.append(
          text('td', test.name),
          text('td', test.outcome),
          text('td', formatDuration(test.duration_ms), 'numeric'),
          text('td', test.unique_contribution, 'numeric'),
        );
        const membership = document.createElement('td');
        for (const item of test.memberships) membership.append(text('span', item, 'badge'));
        if (!test.memberships.length) membership.textContent = '—';
        row.append(membership);
        row.addEventListener('click', () => showDetail(test));
        row.addEventListener('keydown', (event) => {
          if (event.key === 'Enter' || event.key === ' ') {
            event.preventDefault();
            showDetail(test);
          }
        });
        rowsTarget.append(row);
      }
      count.textContent = `${visible.length} of ${tests.length} tests`;
    };

    filter.addEventListener('input', render);
    for (const button of document.querySelectorAll('[data-sort]')) {
      button.addEventListener('click', () => {
        const key = button.dataset.sort;
        sortDirection = sortKey === key ? -sortDirection : 1;
        sortKey = key;
        for (const candidate of document.querySelectorAll('[data-sort]')) {
          candidate.closest('th').removeAttribute('aria-sort');
        }
        button.closest('th').setAttribute('aria-sort', sortDirection === 1 ? 'ascending' : 'descending');
        render();
      });
    }
    render();
    if (tests.length) showDetail(tests[0]);
  }

  function renderCoverage(coverage) {
    const target = document.getElementById('coverage-rows');
    target.replaceChildren();
    for (const row of coverage) {
      const tableRow = document.createElement('tr');
      tableRow.append(
        text('td', row.family),
        text('td', row.file),
        text('td', row.elements, 'numeric'),
        text('td', row.unique_elements, 'numeric'),
        text('td', row.redundant_elements, 'numeric'),
        text('td', row.max_providers, 'numeric'),
      );
      target.append(tableRow);
    }
  }

  function renderRuns(runs, diagnostics) {
    const target = document.getElementById('run-rows');
    target.replaceChildren();
    for (const run of runs) target.append(text('dt', run.label), text('dd', run.value));
    renderDiagnostics(document.getElementById('run-diagnostics'), diagnostics);
  }

  renderOverview(report.overview, report.pareto, report.diagnostics);
  renderPortfolios(report.portfolios);
  renderTests(report.tests);
  renderCoverage(report.coverage);
  renderRuns(report.runs, report.diagnostics);
})();
